//! Tips (R-10, R-13, R-49): Ferrocast never touches the money.
//!
//! Each streamer uses their own provider page (a Razorpay Payment Page with UPI, a Ko-fi
//! page, a Stripe Payment Link) set to "viewer chooses the amount", and points that
//! provider's webhook here. The relay checks the provider's signature, keeps only what an
//! alert needs (name, amount, message, never email or phone), and queues it for the
//! streamer's desktop. The public tip page shows the streamer's display name only.
//!
//! Amounts leave the relay as integer minor units with the provider's digit count; the
//! desktop converts with Ferrocast's own currency table, so a provider's quirks (Stripe
//! sends ISK in hundredths) never change what an alert says.
//!
//! Pro adds branding (`brand`: colours, avatar, banner) and a goal page (`goal`); both show
//! only while the install is Pro, and the free page never changes for anyone else.

use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use hmac::{Hmac, Mac};
use rsa::sha2::Sha256;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::db::Saved;
use crate::{ApiError, AppState, authed, now_ms};

pub(crate) mod brand;
pub(crate) mod creator;
pub mod domains;
pub(crate) mod goal;
pub(crate) mod menu;
#[cfg(test)]
mod pro_tests;
pub(crate) mod recent;

type HmacSha256 = Hmac<Sha256>;

/// The tip routes: the desktop's config, each provider's webhook, the public pages
/// (`/t/<name>`, and `/<name>` on the tip host), and Pro's branding and goal.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::routing::{get, post, put};
    axum::Router::new()
        .route("/v1/tips/config", put(save_config).delete(delete_config))
        .route("/v1/tips/razorpay/{install}", post(razorpay))
        .route("/v1/tips/kofi/{install}", post(kofi))
        .route("/v1/tips/stripe/{install}", post(stripe))
        .route("/v1/pro/tips/brand", get(brand::get_brand).put(brand::put_brand).delete(brand::delete_brand))
        // The image is read with its own cap (1 MB / 3 MB), not the 256 KB JSON limit.
        .route("/v1/pro/tips/brand/{kind}", put(brand::put_image).delete(brand::delete_image))
        .route("/v1/pro/tips/goal", get(goal::get_goal).put(goal::put_goal).delete(goal::delete_goal))
        .route("/v1/pro/tips/menu", get(menu::get_menu).put(menu::put_menu))
        .route(
            "/v1/pro/tips/creator",
            get(creator::get_creator).put(creator::put_creator).delete(creator::delete_creator),
        )
        .route("/v1/pro/tips/domain", get(domains::get_domain).put(domains::put_domain).delete(domains::delete_domain))
        .route("/t/a/{file}", get(brand::asset))
        .route("/t/{handle}", get(page))
        .route("/t/{handle}/goal", get(goal::page))
        .route("/", get(tip_host_home))
        .route("/{handle}", get(tip_host_page))
        .route("/{handle}/goal", get(goal::tip_host_goal))
}

/// `features.tip_brand` in `/v1/pro/status`: Pro's tip page branding and goal. Needs the
/// file store (avatars and banners).
pub(crate) fn brand_available(st: &AppState) -> bool {
    st.blobs().is_ok()
}

/// Pro's tip page counters, listed in `/v1/pro/status` `quotas`.
pub(crate) const QUOTAS: &[crate::quota::Limit] = &[brand::IMAGES_PER_DAY, domains::CHANGES_PER_DAY];

/// `features.tip_domain` in `/v1/pro/status`: Pro's own tip address (Cloudflare for SaaS).
pub(crate) fn domain_available(st: &AppState) -> bool {
    domains::available(st)
}

/// Whether an install has Pro right now (the same rule as the gate and `/v1/pro/status`).
pub(crate) fn install_is_pro(st: &AppState, install: &str) -> bool {
    st.db
        .pro_sub_for_install(install)
        .ok()
        .flatten()
        .is_some_and(|s| crate::billing::access::is_pro(&s.access(), now_ms()))
}

/// How long a lapsed install's branding, goal and menu are kept (R-04).
pub const LAPSED_KEEP_MS: i64 = 30 * 86_400_000;

/// Hourly: goals that ended over 60 days ago go with their rows; branding, goals and
/// menus of installs without Pro are marked lapsed, and deleted (images too) after 30 days.
pub async fn sweep(st: &AppState) {
    let now = now_ms();
    if let Err(e) = st.db.prune_tip_goals(now) {
        tracing::warn!(error = %e, "couldn't prune old tip goals");
    }
    if let Err(e) = st.db.prune_recent_tips(now) {
        tracing::warn!(error = %e, "couldn't prune old recent tips");
    }
    let installs = match st.db.tip_pro_installs() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "couldn't list tip branding");
            return;
        }
    };
    let mut images = Vec::new();
    for install in installs {
        let pro = install_is_pro(st, &install);
        match st.db.mark_tip_lapse(&install, pro, now, LAPSED_KEEP_MS) {
            Ok(gone) => images.extend(gone),
            Err(e) => tracing::warn!(error = %e, "couldn't sweep tip branding"),
        }
    }
    brand::forget_images(st, images).await;
    // Custom addresses: lapsed ones go after 7 days, unfinished ones are checked again.
    domains::sweep(st).await;
}

impl crate::Db {
    /// Installs with tip branding, a goal, a menu, or a creator page.
    fn tip_pro_installs(&self) -> rusqlite::Result<Vec<String>> {
        let c = self.c();
        let mut q = c.prepare(
            "SELECT install_id FROM tip_brand UNION SELECT install_id FROM tip_goals
             UNION SELECT install_id FROM tip_menu UNION SELECT install_id FROM tip_creator",
        )?;
        let rows = q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(rows)
    }

    /// Clears or sets the lapse mark; deletes what lapsed over `keep_ms` ago. Returns the
    /// images that branding used.
    fn mark_tip_lapse(&self, install: &str, pro: bool, now: i64, keep_ms: i64) -> rusqlite::Result<Vec<String>> {
        use rusqlite::params;
        let mut c = self.c();
        let tx = c.transaction()?;
        let mut gone = Vec::new();
        for table in ["tip_brand", "tip_goals", "tip_menu", "tip_creator"] {
            if pro {
                tx.execute(&format!("UPDATE {table} SET lapsed_at = NULL WHERE install_id = ?1"), [install])?;
                continue;
            }
            tx.execute(
                &format!("UPDATE {table} SET lapsed_at = ?2 WHERE install_id = ?1 AND lapsed_at IS NULL"),
                params![install, now],
            )?;
        }
        if !pro {
            let cut = now - keep_ms;
            let imgs: Option<(Option<String>, Option<String>)> = rusqlite::OptionalExtension::optional(tx.query_row(
                "SELECT avatar, banner FROM tip_brand WHERE install_id = ?1 AND lapsed_at < ?2",
                params![install, cut],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))?;
            if let Some((a, b)) = imgs {
                gone.extend(a);
                gone.extend(b);
            }
            tx.execute("DELETE FROM tip_brand WHERE install_id = ?1 AND lapsed_at < ?2", params![install, cut])?;
            tx.execute("DELETE FROM tip_goals WHERE install_id = ?1 AND lapsed_at < ?2", params![install, cut])?;
            tx.execute("DELETE FROM tip_creator WHERE install_id = ?1 AND lapsed_at < ?2", params![install, cut])?;
            // Only the count of codes stays, so an old payment link never means a new item.
            tx.execute(
                "UPDATE tip_menu SET items = json_object('last_code', json_extract(items, '$.last_code'))
                 WHERE install_id = ?1 AND lapsed_at < ?2 AND json_extract(items, '$.items[0]') IS NOT NULL",
                params![install, cut],
            )?;
        }
        tx.commit()?;
        Ok(gone)
    }
}

/// What a streamer sets up, stored on the relay (the webhook secrets are needed to check
/// that a payment notice really came from the provider).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TipConfig {
    pub handle: String,
    pub display_name: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub razorpay: Option<Provider>,
    #[serde(default)]
    pub kofi: Option<Provider>,
    #[serde(default)]
    pub stripe: Option<Provider>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Provider {
    /// The provider's own payment page the tip button opens.
    pub page_url: String,
    /// Razorpay/Stripe webhook secret, or Ko-fi's verification token. Empty on a save keeps
    /// the stored one, so editing the page doesn't mean pasting every secret again.
    #[serde(default)]
    pub secret: String,
    /// Only payments made through this page or link count as tips (Razorpay
    /// `payment_page_id`/`payment_link_id`, Stripe `plink_…`). Without it, every payment on
    /// the account would alert, merch sales included.
    #[serde(default)]
    pub page_id: Option<String>,
    /// Accept the provider's test-mode notices (for trying the setup).
    #[serde(default)]
    pub test_mode: bool,
}

/// Words no tip page name may contain: ours, the platforms', and ones that look official.
const RESERVED_WORDS: &[&str] = &[
    "ferrocast",
    "clearcraft",
    "official",
    "twitch",
    "youtube",
    "kick",
    "razorpay",
    "stripe",
    "kofi",
    "ko-fi",
    "admin",
    "support",
    "staff",
    "security",
    "verify",
];

/// Whole names nobody may claim.
const RESERVED: &[&str] = &[
    "admin",
    "api",
    "app",
    "billing",
    "clearcraft",
    "clearcraftlabs",
    "contact",
    "ferrocast",
    "help",
    "kick",
    "login",
    "official",
    "pay",
    "payment",
    "razorpay",
    "root",
    "security",
    "settings",
    "staff",
    "stripe",
    "support",
    "test",
    "tip",
    "tips",
    "twitch",
    "verify",
    "youtube",
    "ko-fi",
    "kofi",
];

/// Handle changes allowed per install per day, and how long a released handle stays with
/// its last owner before anyone else can take it.
pub const HANDLE_CHANGES_PER_DAY: i64 = 3;
pub const HANDLE_HOLD_MS: i64 = 30 * 86_400_000;

fn valid_handle(h: &str) -> bool {
    (3..=30).contains(&h.len())
        && h.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// The parsed, normalised https URL on one of `hosts`, or `None`.
fn checked_page(url: &str, hosts: &[&str]) -> Option<String> {
    let u = url::Url::parse(url.trim()).ok()?;
    let ok = u.scheme() == "https"
        && u.username().is_empty()
        && u.password().is_none()
        && u.host_str().is_some_and(|h| hosts.iter().any(|ok| h == *ok || h.ends_with(&format!(".{ok}"))));
    ok.then(|| u.to_string())
}

const PROVIDERS: [(&str, &[&str], &str); 3] = [
    ("razorpay", &["razorpay.me", "pages.razorpay.com", "rzp.io"], "Razorpay"),
    ("kofi", &["ko-fi.com"], "Ko-fi"),
    ("stripe", &["buy.stripe.com"], "Stripe"),
];

impl TipConfig {
    fn provider_mut(&mut self, key: &str) -> Option<&mut Option<Provider>> {
        match key {
            "razorpay" => Some(&mut self.razorpay),
            "kofi" => Some(&mut self.kofi),
            "stripe" => Some(&mut self.stripe),
            _ => None,
        }
    }

    /// Fills blank secrets from the stored config, trims, and normalises URLs. Then
    /// refuses anything a viewer could be tricked by.
    pub fn prepare(&mut self, stored: Option<&TipConfig>) -> Result<(), String> {
        self.handle = self.handle.trim().to_lowercase();
        if !valid_handle(&self.handle) {
            return Err("The tip page name must be 3 to 30 lowercase letters, numbers, - or _.".into());
        }
        if RESERVED.contains(&self.handle.as_str()) || RESERVED_WORDS.iter().any(|w| self.handle.contains(w)) {
            return Err("That tip page name is reserved. Pick another.".into());
        }
        self.display_name = clean_text(&self.display_name, usize::MAX);
        if self.display_name.is_empty() || self.display_name.chars().count() > 40 {
            return Err("The display name must be 1 to 40 characters.".into());
        }
        if self.message.chars().count() > 280 {
            return Err("The tip page message can be up to 280 characters.".into());
        }
        self.message = clean_text(&self.message, 280);
        for (key, hosts, name) in PROVIDERS {
            let old = stored.and_then(|s| match key {
                "razorpay" => s.razorpay.clone(),
                "kofi" => s.kofi.clone(),
                _ => s.stripe.clone(),
            });
            let Some(slot) = self.provider_mut(key) else { continue };
            let Some(p) = slot.as_mut() else { continue };
            p.page_url = checked_page(&p.page_url, hosts)
                .ok_or_else(|| format!("The {name} link must be an https link on {}.", hosts.join(" or ")))?;
            p.secret = p.secret.trim().to_string();
            if p.secret.is_empty()
                && let Some(o) = &old
            {
                p.secret = o.secret.clone();
            }
            if p.secret.is_empty() {
                return Err(format!("Add the {name} webhook secret so payments can be checked."));
            }
            check_secret(key, name, &p.secret)?;
            p.page_id = p.page_id.as_ref().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            if let Some(id) = &p.page_id {
                // Only ids a webhook actually carries can be matched; anything else would
                // silently drop every tip.
                let ok = matches!(key, "razorpay" | "stripe")
                    && id.starts_with("plink_")
                    && id.len() <= 64
                    && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !ok {
                    return Err(format!(
                        "The {name} link id must be a Payment Link id that starts with plink_ (or leave it empty)."
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Refuses secrets that are clearly the wrong thing, before they're stored on a public server.
fn check_secret(key: &str, name: &str, secret: &str) -> Result<(), String> {
    if secret.len() > 200 {
        return Err(format!("That {name} secret is too long to be a webhook secret."));
    }
    if key == "stripe" {
        if ["sk_", "rk_", "pk_"].iter().any(|p| secret.starts_with(p)) {
            return Err("That's a Stripe API key. Paste the webhook signing secret instead (it starts with whsec_), \
                        and if you shared a live key anywhere, roll it in the Stripe dashboard."
                .into());
        }
        if !secret.starts_with("whsec_") {
            return Err("The Stripe webhook signing secret starts with whsec_. Copy it from the webhook's page.".into());
        }
    } else if secret.len() < 8 {
        return Err(format!("The {name} webhook secret is too short. Use at least 8 characters."));
    }
    Ok(())
}

/// Strips control, zero-width and text-direction characters (a name can't make an alert
/// read backwards or hide text), trims, and caps the length.
pub fn clean_text(s: &str, max: usize) -> String {
    let bad = |c: char| {
        c.is_control()
            // U+200D (zero-width joiner) stays: emoji like 👨‍👩‍👧 are built with it.
            || matches!(
                c,
                '\u{200B}' | '\u{200C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}' | '\u{00AD}' | '\u{061C}' | '\u{2028}' | '\u{2029}'
            )
    };
    s.chars().filter(|c| !bad(*c)).collect::<String>().trim().chars().take(max).collect()
}

/// JSON body whose errors use the `{error:{…}}` shape.
#[derive(Debug)]
pub struct Body<T>(pub T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        axum::Json::<T>::from_request(req, state).await.map(|axum::Json(v)| Body(v)).map_err(|e| match e.status() {
            StatusCode::PAYLOAD_TOO_LARGE => ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                format!("The settings are over the {} KB limit.", crate::BODY_LIMIT / 1024),
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE => ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_type",
                "Send the settings as JSON (Content-Type: application/json).",
            ),
            _ => ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid",
                format!("The settings aren't valid: {}", e.body_text()),
            ),
        })
    }
}

/// A webhook's raw body, with size errors in the `{error:{…}}` shape.
#[derive(Debug)]
pub struct Raw(pub axum::body::Bytes);

impl<S: Send + Sync> FromRequest<S> for Raw {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        axum::body::Bytes::from_request(req, state).await.map(Raw).map_err(|e| {
            if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "too_large",
                    format!("Notices can be up to {} KB.", crate::BODY_LIMIT / 1024),
                )
            } else {
                ApiError::new(StatusCode::BAD_REQUEST, "bad_body", "The notice's body couldn't be read.")
            }
        })
    }
}

/// The saved config as the desktop may keep it: normalised, secrets replaced by flags.
fn public_config(cfg: &TipConfig) -> Value {
    let provider = |p: &Option<Provider>| {
        p.as_ref().map(|p| {
            json!({ "page_url": p.page_url, "page_id": p.page_id, "test_mode": p.test_mode, "has_secret": !p.secret.is_empty() })
        })
    };
    json!({
        "handle": cfg.handle, "display_name": cfg.display_name, "message": cfg.message,
        "razorpay": provider(&cfg.razorpay), "kofi": provider(&cfg.kofi), "stripe": provider(&cfg.stripe),
    })
}

/// `PUT /v1/tips/config`
pub async fn save_config(
    State(st): State<AppState>,
    headers: HeaderMap,
    Body(cfg): Body<TipConfig>,
) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    Ok(axum::Json(save_for(&st, &install, cfg)?).into_response())
}

/// Checks and saves an install's tip page (a PC's, or a cloud account's cloud install):
/// `{ config, page_url, webhooks }`, secrets never in it.
pub(crate) fn save_for(st: &AppState, install: &str, mut cfg: TipConfig) -> Result<Value, ApiError> {
    let stored = config_for(st, install);
    cfg.prepare(stored.as_ref()).map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, "invalid", m))?;
    let json = serde_json::to_string(&cfg).unwrap_or_default();
    match st.db.set_tip_config(install, &cfg.handle, &json, HANDLE_HOLD_MS, HANDLE_CHANGES_PER_DAY) {
        Ok(Saved::Yes) => {}
        Ok(Saved::Taken) => {
            return Err(ApiError::new(StatusCode::CONFLICT, "taken", "That tip page name is taken.")
                .hint("Pick another name; names someone just let go stay with them for 30 days."));
        }
        Ok(Saved::TooManyChanges) => {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "You changed your tip page name too often today.",
            )
            .hint("Try again tomorrow. Your current name keeps working."));
        }
        Err(e) => return Err(ApiError::db(e)),
    }
    Ok(saved_view(st, install, &cfg))
}

fn saved_view(st: &AppState, install: &str, cfg: &TipConfig) -> Value {
    let base = &st.cfg.public_url;
    json!({
        "config": public_config(cfg),
        "page_url": page_url(&st.cfg, &cfg.handle),
        "webhooks": {
            "razorpay": format!("{base}/v1/tips/razorpay/{install}"),
            "kofi": format!("{base}/v1/tips/kofi/{install}"),
            "stripe": format!("{base}/v1/tips/stripe/{install}"),
        }
    })
}

/// An install's saved tip page as `{ config, page_url, webhooks }`, or `None` without one.
pub(crate) fn saved_for(st: &AppState, install: &str) -> Option<Value> {
    config_for(st, install).map(|cfg| saved_view(st, install, &cfg))
}

/// `DELETE /v1/tips/config`: takes the page down (the name stays held for its owner).
pub async fn delete_config(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    st.db.delete_tip_config(&install).map_err(ApiError::db)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn config_for(st: &AppState, install: &str) -> Option<TipConfig> {
    st.db.tip_config(install).ok().flatten().and_then(|j| serde_json::from_str(&j).ok())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// A tip page's public link: on the tip host when there is one, else under the relay.
pub(crate) fn page_url(cfg: &crate::Config, handle: &str) -> String {
    match &cfg.tip_url {
        Some(tip) => format!("{tip}/{handle}"),
        None => format!("{}/t/{handle}", cfg.public_url),
    }
}

/// Whether this request came in on the tip host (`RELAY_TIP_URL`).
fn on_tip_host(st: &AppState, headers: &HeaderMap) -> bool {
    let Some(tip) = &st.cfg.tip_url else { return false };
    let want = tip.split_once("://").map_or(tip.as_str(), |(_, h)| h);
    headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok()).is_some_and(|h| h.eq_ignore_ascii_case(want))
}

fn not_found() -> Response {
    let mut res = (StatusCode::NOT_FOUND, Html(shell("Not found", "<p class=lead>There's no tip page here.</p>")))
        .into_response();
    page_headers(&mut res);
    res
}

/// The public pages' headers: no scripts, nothing from other sites, images from here only.
fn page_headers(res: &mut Response) {
    let h = res.headers_mut();
    h.insert(
        "content-security-policy",
        axum::http::HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"),
    );
    // "Live now", goals and contact details change: no copy may outlive them.
    h.insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
    h.insert("referrer-policy", axum::http::HeaderValue::from_static("no-referrer"));
    h.insert("x-content-type-options", axum::http::HeaderValue::from_static("nosniff"));
}

/// `GET /` on the tip host: there's nothing to list, so point at Ferrocast.
pub async fn tip_host_home(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !on_tip_host(&st, &headers) {
        return not_found();
    }
    axum::response::Redirect::temporary("https://ferrocast.clearcraftlabs.com").into_response()
}

/// `GET /{handle}` on the tip host: the tip page. Anywhere else it's not a page.
pub async fn tip_host_page(State(st): State<AppState>, headers: HeaderMap, path: Path<String>) -> Response {
    if !on_tip_host(&st, &headers) {
        return not_found();
    }
    page(State(st), path).await
}

/// `GET /t/{handle}`: the public tip page. Static HTML, no scripts, no trackers. A Pro
/// install's page has its colours, avatar, banner and goal.
pub async fn page(State(st): State<AppState>, Path(handle): Path<String>) -> Response {
    page_html(&st, &handle)
}

const RAZORPAY_SVG: &str = "<svg width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"#0C2451\" aria-hidden=\"true\"><path d=\"M22.436 0l-11.91 7.773-1.174 4.276 6.625-4.297L11.65 24h4.391l6.395-24zM14.26 10.098L3.389 17.166 1.564 24h9.008l3.688-13.902Z\"/></svg>";
const KOFI_SVG: &str = "<svg width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"#FF6433\" aria-hidden=\"true\"><path d=\"M11.351 2.715c-2.7 0-4.986.025-6.83.26C2.078 3.285 0 5.154 0 8.61c0 3.506.182 6.13 1.585 8.493 1.584 2.701 4.233 4.182 7.662 4.182h.83c4.209 0 6.494-2.234 7.637-4a9.5 9.5 0 0 0 1.091-2.338C21.792 14.688 24 12.22 24 9.208v-.415c0-3.247-2.13-5.507-5.792-5.87-1.558-.156-2.65-.208-6.857-.208m0 1.947c4.208 0 5.09.052 6.571.182 2.624.311 4.13 1.584 4.13 4v.39c0 2.156-1.792 3.844-3.87 3.844h-.935l-.156.649c-.208 1.013-.597 1.818-1.039 2.546-.909 1.428-2.545 3.064-5.922 3.064h-.805c-2.571 0-4.831-.883-6.078-3.195-1.09-2-1.298-4.155-1.298-7.506 0-2.181.857-3.402 3.012-3.714 1.533-.233 3.559-.26 6.39-.26m6.547 2.287c-.416 0-.65.234-.65.546v2.935c0 .311.234.545.65.545 1.324 0 2.051-.754 2.051-2s-.727-2.026-2.052-2.026m-10.39.182c-1.818 0-3.013 1.48-3.013 3.142 0 1.533.858 2.857 1.949 3.897.727.701 1.87 1.429 2.649 1.896a1.47 1.47 0 0 0 1.507 0c.78-.467 1.922-1.195 2.623-1.896 1.117-1.039 1.974-2.364 1.974-3.897 0-1.662-1.247-3.142-3.039-3.142-1.065 0-1.792.545-2.338 1.298-.493-.753-1.246-1.298-2.312-1.298\"/></svg>";
const STRIPE_SVG: &str = "<svg width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"#635BFF\" aria-hidden=\"true\"><path d=\"M13.976 9.15c-2.172-.806-3.356-1.426-3.356-2.409 0-.831.683-1.305 1.901-1.305 2.227 0 4.515.858 6.09 1.631l.89-5.494C18.252.975 15.697 0 12.165 0 9.667 0 7.589.654 6.104 1.872 4.56 3.147 3.757 4.992 3.757 7.218c0 4.039 2.467 5.76 6.476 7.219 2.585.92 3.445 1.574 3.445 2.583 0 .98-.84 1.545-2.354 1.545-1.875 0-4.965-.921-6.99-2.109l-.9 5.555C5.175 22.99 8.385 24 11.714 24c2.641 0 4.843-.624 6.328-1.813 1.664-1.305 2.525-3.236 2.525-5.732 0-4.128-2.524-5.851-6.594-7.305h.003z\"/></svg>";

/// The tip page for `handle`.
pub(crate) fn page_html(st: &AppState, handle: &str) -> Response {
    let found = st
        .db
        .tip_install_by_handle(&handle.to_lowercase())
        .ok()
        .flatten()
        .and_then(|(install, j)| serde_json::from_str::<TipConfig>(&j).ok().map(|c| (install, c)));
    let Some((install, cfg)) = found else {
        let mut res =
            (StatusCode::NOT_FOUND, Html(shell("Not found", "<p class=lead>There's no tip page with this name.</p>")))
                .into_response();
        page_headers(&mut res);
        return res;
    };
    let pro = install_is_pro(st, &install);
    let cloud = matches!(st.db.cloud_account_by_install(&install), Ok(Some(_)));
    let brand =
        if pro { st.db.tip_brand(&install).ok().flatten().unwrap_or_default() } else { brand::Brand::default() };
    let mut ways = String::new();
    for (p, svg, label, hint) in [
        (&cfg.razorpay, RAZORPAY_SVG, "UPI or card", "Razorpay"),
        (&cfg.kofi, KOFI_SVG, "Ko-fi", "Card or PayPal"),
        (&cfg.stripe, STRIPE_SVG, "Card", "Stripe"),
    ] {
        if let Some(p) = p {
            let cls = if ways.is_empty() { "way main" } else { "way" };
            ways.push_str(&format!(
                "<a class=\"{cls}\" href=\"{}\" rel=\"noopener noreferrer\">\
                 <span class=logo aria-hidden=\"true\">{svg}</span>\
                 <span class=way-text><b>{label}</b><span class=way-hint>{hint}</span></span>\
                 <span class=arr aria-hidden=\"true\">→</span></a>",
                esc(&p.page_url)
            ));
        }
    }
    let banner = match brand.banner.as_deref() {
        Some(b) => format!(
            "<div class=\"hero-banner rise\"><img class=banner src=\"{}\" alt=\"\" width=1500 height=500></div>",
            esc(&brand::asset_path(b))
        ),
        None => "<div class=\"hero-banner empty rise\" aria-hidden=\"true\"></div>".into(),
    };
    let avatar = match brand.avatar.as_deref() {
        Some(a) => format!(
            "<img class=\"avatar rise d2\" src=\"{}\" alt=\"\" width=132 height=132>",
            esc(&brand::asset_path(a))
        ),
        None => {
            let initial = cfg
                .display_name
                .chars()
                .find(|c| !c.is_whitespace())
                .map_or_else(|| "?".to_string(), |c| c.to_uppercase().to_string());
            format!("<div class=\"avatar fallback rise d2\" aria-hidden=\"true\">{}</div>", esc(&initial))
        }
    };
    let name = esc(&cfg.display_name);
    let about = if cfg.message.is_empty() {
        String::new()
    } else {
        format!("<div class=\"card about rise d3\"><h2>About</h2><p>{}</p></div>", esc(&cfg.message))
    };
    let goal = if pro { goal_card(st, &install) } else { String::new() };
    let menu = if pro && !cloud { menu::section(st, &install, &cfg) } else { String::new() };
    let recent = if pro { recent::card(st, &install) } else { String::new() };
    let creator = if pro { creator::render(st, &install) } else { creator::Rendered::default() };
    let support_inner = if ways.is_empty() {
        format!("<h2>Support {name}</h2><p class=empty-tips>Tips aren't set up yet.</p>")
    } else {
        format!(
            "<h2>Support {name}</h2>\
             <p class=hint>Your name and message show on stream.</p>\
             <div class=ways>{ways}</div>\
             <p class=safe>Paid straight to {name}. Ferrocast never sees your card or bank details.</p>"
        )
    };
    let support = format!("<aside class=\"support rise d2\"><div class=card>{support_inner}</div></aside>");
    let cols = if about.is_empty() && goal.is_empty() && menu.is_empty() && recent.is_empty() && !creator.has_cards() {
        format!("<div class=\"cols solo\">{support}</div>")
    } else {
        format!(
            "<div class=cols><div class=stack>{}{about}{goal}{menu}{}{}{recent}</div>{support}</div>",
            creator.next_html, creator.work_html, creator.links_html
        )
    };
    let body = format!(
        "{banner}<section class=profile>{avatar}<div class=\"who rise d2\"><h1>{name}</h1></div></section>{}{cols}",
        creator.live_html
    );
    let html = tip_shell(&format!("Tip {}", cfg.display_name), &body, &brand.palette(), creator.css());
    let mut res = Html(html).into_response();
    page_headers(&mut res);
    res
}

/// The goal's progress on the tip page. Not a link: the page itself is where viewers tip,
/// so a click must not send them to the separate goal page.
fn goal_card(st: &AppState, install: &str) -> String {
    let Some(g) = st.db.tip_goal(install).ok().flatten() else { return String::new() };
    let Some(p) = goal::progress(st, &g) else { return String::new() };
    format!(
        "<div class=\"card goal rise d3\">\
         <div class=goal-top><h2>{}</h2><span class=\"pct num\">{}%</span></div>\
         <div class=\"raised num\">{} <small>of {}</small></div>\
         {}</div>",
        esc(&g.title),
        p.pct,
        esc(&p.raised),
        esc(&p.target),
        goal::bar(p.pct, &g.title),
    )
}

fn tip_shell(title: &str, body: &str, p: &brand::Palette, extra_css: &str) -> String {
    let light = p.scheme == "light";
    let scheme_meta = if light { "only light" } else { "only dark" };
    let card_shadow = if light {
        "0 1px 2px rgba(15,23,42,.05),0 24px 48px -28px rgba(15,23,42,.22)"
    } else {
        "0 1px 2px rgba(0,0,0,.3),0 24px 48px -28px rgba(0,0,0,.6)"
    };
    let logo_bg = if light { "var(--bg)" } else { "rgba(255,255,255,.95)" };
    let backdrop = if light { "rgba(15,23,42,.42)" } else { "rgba(0,0,0,.6)" };
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <meta name=color-scheme content=\"{scheme_meta}\">\
         <meta name=darkreader-lock>\
         <meta name=robots content=noindex>\
         <title>{}</title><style>\
         :root{{{css_vars};--ease:cubic-bezier(.22,1,.36,1)}}\
         *{{box-sizing:border-box}}html,body{{margin:0}}\
         body{{background:var(--bg);color:var(--fg);font:16px/1.55 system-ui,-apple-system,\"Segoe UI\",sans-serif;-webkit-font-smoothing:antialiased}}\
         a:focus-visible,button:focus-visible{{outline:2px solid var(--accent);outline-offset:2px}}\
         .num{{font-variant-numeric:tabular-nums}}\
         .wrap{{width:min(1080px,100% - 40px);margin:20px auto 0}}\
         .hero-banner{{aspect-ratio:3/1;border-radius:28px;overflow:hidden;background:var(--glow)}}\
         .hero-banner.empty{{aspect-ratio:auto;height:120px}}\
         .hero-banner .banner{{width:100%;height:100%;object-fit:cover;display:block}}\
         .profile{{position:relative;z-index:1;display:grid;grid-template-columns:auto 1fr;gap:22px;align-items:start;padding:0 28px;margin-top:-66px}}\
         .profile .who{{padding-top:80px}}\
         .avatar{{width:132px;height:132px;border-radius:50%;border:6px solid var(--bg);object-fit:cover;background:var(--surface);display:block}}\
         .avatar.fallback{{display:grid;place-items:center;background:var(--glow);color:var(--accent);font:800 52px/1 ui-rounded,system-ui,-apple-system,\"Segoe UI\",sans-serif;user-select:none}}\
         .who{{padding-bottom:8px;min-width:0}}\
         h1{{font:800 clamp(30px,4vw,42px)/1.05 ui-rounded,system-ui,-apple-system,\"Segoe UI\",sans-serif;letter-spacing:-.025em;margin:0;overflow-wrap:anywhere}}\
         .cols{{display:grid;grid-template-columns:minmax(0,1.55fr) minmax(0,1fr);gap:24px;margin:32px 0 56px;align-items:start}}\
         .cols.solo{{grid-template-columns:minmax(0,520px)}}\
         .card{{background:var(--surface);border:1px solid var(--line);border-radius:24px;padding:26px}}\
         .card h2{{font:800 20px/1.2 ui-rounded,system-ui,-apple-system,\"Segoe UI\",sans-serif;margin:0 0 14px;letter-spacing:-.02em;overflow-wrap:anywhere}}\
         .stack{{display:grid;gap:24px;min-width:0}}\
         .about p{{margin:0;color:var(--fg);font-size:17px;overflow-wrap:anywhere}}\
         .goal{{display:block;color:inherit}}\
         .goal-top{{display:flex;justify-content:space-between;align-items:baseline;gap:12px}}\
         .goal-top h2{{margin:0}}\
         .goal .raised{{font:800 40px/1 ui-rounded,system-ui,-apple-system,\"Segoe UI\",sans-serif;letter-spacing:-.03em;margin:16px 0 0;overflow-wrap:anywhere}}\
         .goal .raised small{{font:500 16px system-ui,-apple-system,\"Segoe UI\",sans-serif;color:var(--muted);letter-spacing:0}}\
         .menu-list{{display:grid;gap:10px}}\
         .menu-item{{width:100%;font:inherit;color:var(--fg);text-align:left;display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap;padding:14px 16px;border-radius:18px;border:1px solid var(--line);background:var(--surface);cursor:pointer;transition:border-color .2s,transform .15s var(--ease),background .2s}}\
         .menu-item:hover{{border-color:var(--accent);background:var(--glow)}}.menu-item:active{{transform:scale(.985)}}\
         .menu-main{{min-width:0;flex:1 1 150px}}.menu-title{{display:block;font-weight:700;overflow-wrap:anywhere}}\
         .menu-side{{display:flex;align-items:center;gap:10px;flex:none;margin-left:auto}}.menu-price{{font-weight:700;white-space:nowrap}}\
         .menu-act{{padding:6px 12px;border-radius:99px;font-size:13px;font-weight:700;background:var(--accent-fill);color:var(--on-accent);white-space:nowrap}}\
         .menu-act.off{{background:var(--surface);color:var(--fg);border:1px solid var(--line)}}\
         .sheet{{inset:0;width:min(460px,calc(100% - 32px));max-height:calc(100dvh - 32px);margin:auto;padding:24px;border-radius:24px;border:1px solid var(--line);background:var(--surface);color:var(--fg);box-shadow:{card_shadow};overflow:auto}}\
         .sheet:popover-open{{display:grid;gap:16px}}\
         .sheet::backdrop{{background:{backdrop}}}\
         .sheet-top{{display:flex;justify-content:space-between;align-items:flex-start;gap:12px}}\
         .sheet-head{{min-width:0}}.sheet-head h3{{font:800 22px/1.2 ui-rounded,system-ui,-apple-system,\"Segoe UI\",sans-serif;margin:0;letter-spacing:-.02em;overflow-wrap:anywhere}}\
         .sheet-price{{margin:6px 0 0;font:800 24px/1.1 ui-rounded,system-ui,-apple-system,\"Segoe UI\",sans-serif;letter-spacing:-.02em}}\
         .sheet-close{{width:44px;height:44px;border-radius:50%;border:1px solid var(--line);background:var(--surface);color:var(--fg);font:600 22px/1 system-ui,sans-serif;display:grid;place-items:center;flex:none;cursor:pointer;transition:border-color .2s,background .2s}}\
         .sheet-close:hover{{border-color:var(--accent);background:var(--glow)}}\
         .sheet-ask{{margin:0;background:var(--bg);border:1px solid var(--line);color:var(--fg);font-size:15px;padding:12px 14px;border-radius:14px;overflow-wrap:anywhere}}\
         .sheet-unavailable{{margin:0;padding:14px;border-radius:16px;border:1px solid var(--line);color:var(--fg);font-weight:600;text-align:center}}\
         .sheet-note{{margin:0;text-wrap:balance;color:var(--muted);font-size:13px;line-height:1.45;text-align:center}}\
         .recent ul{{list-style:none;margin:14px 0 0;padding:0;display:grid}}\
         .recent li{{display:grid;grid-template-columns:36px 1fr auto;gap:12px;align-items:center;padding:12px 0;border-top:1px solid var(--line)}}\
         .recent li:first-child{{border-top:0;padding-top:4px}}\
         .recent .av{{width:36px;height:36px;border-radius:50%;display:grid;place-items:center;background:var(--surface);border:1px solid var(--line);font-weight:700}}\
         .recent .tx{{min-width:0}}.recent .tx b{{display:block;overflow-wrap:anywhere}}.recent .tx p{{margin:2px 0 0;color:var(--muted);font-size:14px;overflow-wrap:anywhere}}\
         .recent .amt{{text-align:right;white-space:nowrap}}.recent .amt b{{display:block}}.recent .amt small{{color:var(--muted);font-size:13px}}\
         .bar{{height:12px;border-radius:99px;background:var(--glow);margin-top:16px;overflow:hidden}}\
         .bar span{{display:block;height:100%;border-radius:99px;background:var(--accent)}}\
         .pct{{color:var(--muted);font-weight:700;flex:none}}\
         .support{{position:sticky;top:20px;padding:8px;border-radius:32px;background:var(--glow);min-width:0}}\
         .support .card{{border:0;box-shadow:{card_shadow}}}\
         .support h2{{font-size:24px;margin-bottom:4px}}\
         .support .hint{{color:var(--muted);margin:0 0 18px}}\
         .ways{{display:grid;gap:10px}}\
         .way{{display:flex;align-items:center;gap:14px;padding:14px;border-radius:18px;border:1px solid var(--line);background:var(--surface);color:var(--fg);text-decoration:none;transition:border-color .2s,transform .15s var(--ease),background .2s}}\
         .way:hover{{border-color:var(--accent);background:var(--glow)}}.way:active{{transform:scale(.985)}}\
         .way .logo{{width:44px;height:44px;border-radius:13px;display:grid;place-items:center;background:{logo_bg};flex:none}}\
         .way .logo svg{{width:24px;height:24px;display:block}}\
         .way-text{{min-width:0}}.way b{{display:block}}\
         .way-hint{{display:block;color:var(--muted);font-size:14px}}\
         .way .arr{{margin-left:auto;font-size:20px;line-height:1;color:var(--muted);flex:none;transition:transform .2s var(--ease),color .2s}}\
         .way:hover .arr{{transform:translateX(3px);color:var(--accent-fill)}}\
         .way.main{{background:var(--accent-fill);border-color:var(--accent-fill);color:var(--on-accent)}}\
         .way.main .way-hint,.way.main .arr{{color:var(--on-accent)}}\
         .way.main .logo{{background:rgba(255,255,255,.95)}}\
         .way.main:hover{{background:var(--accent-fill);filter:brightness(1.06)}}\
         .way.main:hover .arr{{color:var(--on-accent)}}\
         .way.main:focus-visible{{outline-color:var(--fg)}}\
         .safe{{color:var(--muted);font-size:13px;line-height:1.45;text-align:center;margin:16px 0 0;overflow-wrap:anywhere}}\
         .empty-tips{{color:var(--muted);margin:12px 0 0}}\
         footer{{display:flex;justify-content:center;align-items:center;color:var(--muted);font-size:14px;padding:0 0 40px}}\
         @media (prefers-reduced-motion:no-preference){{\
           .rise{{opacity:0;transform:translateY(14px);animation:rise .7s var(--ease) forwards}}\
           .d2{{animation-delay:.08s}}.d3{{animation-delay:.16s}}.d4{{animation-delay:.24s}}\
           @keyframes rise{{to{{opacity:1;transform:none}}}}\
           @keyframes bar{{from{{width:0}}}}\
           @keyframes sheet{{from{{opacity:0;transform:translateY(24px)}}}}\
           .sheet:popover-open{{animation:sheet .28s var(--ease)}}\
           .bar span{{animation:bar 1.2s var(--ease) .25s backwards}}\
         }}\
         @media (max-width:900px){{\
           .cols,.cols.solo{{grid-template-columns:1fr}}\
           .support{{position:static;order:-1}}\
         }}\
         @media (max-width:600px){{\
           .wrap{{width:calc(100% - 24px);margin-top:12px}}\
           .hero-banner{{border-radius:22px}}\
           .profile{{grid-template-columns:1fr;gap:10px;padding:0 6px;margin-top:-48px}}\
           .avatar{{width:96px;height:96px;border-width:5px}}\
           .avatar.fallback{{font-size:38px}}\
           .profile .who{{padding:0}}\
           .card{{padding:20px;border-radius:22px}}\
           .support{{border-radius:28px}}\
           .cols{{margin-top:22px;gap:16px}}\
           .stack{{gap:16px}}\
           .goal .raised{{font-size:34px}}\
           .menu-act:not(.off){{display:none}}\
           .sheet{{inset:auto 0 0 0;width:100%;max-width:100%;max-height:85dvh;margin:0;border-radius:24px 24px 0 0;border-left:0;border-right:0;border-bottom:0;padding:20px 20px calc(20px + env(safe-area-inset-bottom))}}\
         }}\
         {extra_css}</style></head><body><div class=wrap><main>{body}</main><footer>Tip page by Ferrocast</footer></div></body></html>",
        esc(title),
        css_vars = p.css_vars(),
    )
}

fn shell(title: &str, body: &str) -> String {
    shell_with(title, body, &brand::Palette::default(), "", false)
}

/// A public page: the palette's colours, `head` added to `<head>`, and for OBS a
/// transparent page with nothing but the content.
fn shell_with(title: &str, body: &str, p: &brand::Palette, head: &str, overlay: bool) -> String {
    let page_bg = if overlay {
        "background:transparent".to_string()
    } else {
        "background:radial-gradient(1200px 600px at 50% 110%,var(--glow) 0,var(--bg) 60%)".to_string()
    };
    format!(
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <meta name=robots content=noindex>{head}<title>{}</title><style>\
         :root{{{}}}\
         body{{margin:0;min-height:100dvh;display:grid;place-items:center;{page_bg};color:var(--fg);font:16px/1.5 system-ui,-apple-system,Segoe UI,sans-serif;padding:24px;box-sizing:border-box}}\
         main{{width:min(440px,100%);text-align:center}}h1{{font-size:clamp(28px,7vw,40px);margin:0 0 8px;letter-spacing:-.02em;overflow-wrap:anywhere}}\
         .lead{{color:var(--muted);margin:0 0 28px;overflow-wrap:anywhere}}.buttons{{display:grid;gap:12px;margin-bottom:28px}}\
         .btn{{display:flex;justify-content:space-between;align-items:center;padding:16px 20px;border-radius:14px;background:var(--surface);border:1px solid var(--line);color:var(--fg);text-decoration:none;font-weight:600}}\
         .btn:hover,.btn:focus-visible{{border-color:var(--accent);outline:none}}.btn small{{color:var(--muted);font-weight:400}}\
         .btn.primary{{justify-content:center;background:var(--accent-fill);border-color:var(--accent-fill);color:var(--on-accent)}}\
         .btn.primary:focus-visible{{outline:2px solid var(--fg);outline-offset:2px}}\
         .banner{{display:block;width:100%;height:auto;aspect-ratio:3/1;object-fit:cover;border-radius:16px;margin:0 0 20px;background:var(--surface)}}\
         .avatar{{display:block;width:96px;height:96px;border-radius:50%;object-fit:cover;margin:0 auto 16px;background:var(--surface);border:3px solid var(--bg)}}\
         .avatar.over{{margin-top:-68px;position:relative}}\
         .eyebrow{{color:var(--muted);margin:0 0 4px;font-weight:600}}\
         .bar{{height:14px;border-radius:99px;background:var(--surface);border:1px solid var(--line);overflow:hidden;margin:20px 0 12px}}\
         .bar span{{display:block;height:100%;background:var(--accent);border-radius:99px;min-width:4px}}\
         .nums{{margin:0 0 4px;font-size:18px}}.nums strong{{font-size:28px;letter-spacing:-.02em}}.pct{{color:var(--muted);margin-left:6px}}\
         .goal{{display:block;text-align:left;padding:16px 20px;border-radius:14px;background:var(--surface);border:1px solid var(--line);color:var(--fg);text-decoration:none;margin:0 0 28px}}\
         .goal:hover,.goal:focus-visible{{border-color:var(--accent);outline:none}}\
         .goal-head{{display:flex;justify-content:space-between;gap:12px;font-weight:600;flex-wrap:wrap}}.goal .bar{{margin:10px 0 0;height:10px}}\
         .ov{{width:min(640px,100%);text-align:left;text-shadow:0 1px 3px rgba(0,0,0,.6)}}.ov-title{{font-size:28px;font-weight:700;margin:0}}\
         .ov .bar{{height:22px;box-shadow:0 2px 8px rgba(0,0,0,.35)}}\
         .fine{{color:var(--muted);font-size:13px}}.muted{{color:var(--muted)}}</style><main>{}</main></html>",
        esc(title),
        p.css_vars(),
        body
    )
}

#[cfg(test)]
mod page_tests {
    use super::*;

    fn test_state() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Db::open(&dir.path().join("relay.db")).unwrap();
        let st = AppState::new(crate::Config::from_env(), db);
        (dir, st)
    }

    fn save_page(st: &AppState, install: &str, cfg: &TipConfig) {
        let j = serde_json::to_string(cfg).unwrap();
        assert_eq!(
            st.db.set_tip_config(install, &cfg.handle, &j, HANDLE_HOLD_MS, HANDLE_CHANGES_PER_DAY).unwrap(),
            Saved::Yes
        );
    }

    async fn render(st: &AppState, handle: &str) -> (StatusCode, HeaderMap, String) {
        let res = page_html(st, handle);
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn free_page_uses_light_default_fallbacks_and_escapes_everything() {
        let (_dir, st) = test_state();
        let cfg = TipConfig {
            handle: "arya".into(),
            display_name: "<b>arya</b> & Co".into(),
            message: String::new(),
            razorpay: None,
            kofi: None,
            stripe: None,
        };
        save_page(&st, "inst_free", &cfg);

        let (status, headers, html) = render(&st, "arya").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers["content-security-policy"],
            "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
        );
        assert!(html.contains("color-scheme:light;--bg:#f3f4f7;--glow:#eaf0ff;--fg:#151821;--muted:#5f6775;--accent:#3461f5;--accent-fill:#3461f5;--on-accent:#ffffff;--surface:#ffffff;--line:#e4e6eb"), "{html}");
        assert!(html.contains("<meta name=color-scheme content=\"only light\">"));
        assert!(html.contains("<div class=\"hero-banner empty rise\" aria-hidden=\"true\"></div>"));
        assert!(html.contains("<div class=\"avatar fallback rise d2\" aria-hidden=\"true\">&lt;</div>"), "{html}");
        assert!(html.contains("<h1>&lt;b&gt;arya&lt;/b&gt; &amp; Co</h1>"));
        assert!(html.contains("<h2>Support &lt;b&gt;arya&lt;/b&gt; &amp; Co</h2>"));
        assert!(html.contains("class=\"cols solo\""));
        assert!(!html.contains("<h2>About</h2>"));
        assert!(html.contains("Tips aren't set up yet."));
        assert!(html.contains("<footer>Tip page by Ferrocast</footer>"));
        for forbidden in ["<script", "fonts.googleapis.com", "cdn.simpleicons.org", "unpkg.com"] {
            assert!(!html.contains(forbidden), "unexpected {forbidden}");
        }
    }

    #[tokio::test]
    async fn provider_rows_highlight_first_provider_and_inline_svgs() {
        let (_dir, st) = test_state();
        let cfg = TipConfig {
            handle: "mira".into(),
            display_name: "Mira".into(),
            message: "Stream <script>alert(1)</script> fund".into(),
            razorpay: None,
            kofi: Some(Provider { page_url: "https://ko-fi.com/mira".into(), ..Provider::default() }),
            stripe: Some(Provider { page_url: "https://buy.stripe.com/test_mira".into(), ..Provider::default() }),
        };
        save_page(&st, "inst_rows", &cfg);

        let (status, _, html) = render(&st, "mira").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains("class=\"cols solo\""));
        assert!(html.contains("<div class=\"card about rise d3\"><h2>About</h2><p>Stream &lt;script&gt;alert(1)&lt;/script&gt; fund</p></div>"));
        assert!(html.contains("<a class=\"way main\" href=\"https://ko-fi.com/mira\""));
        assert!(html.contains("<b>Ko-fi</b><span class=way-hint>Card or PayPal</span>"));
        assert!(html.contains("<a class=\"way\" href=\"https://buy.stripe.com/test_mira\""));
        assert!(html.contains("<b>Card</b><span class=way-hint>Stripe</span>"));
        assert!(html.contains("fill=\"#FF6433\" aria-hidden=\"true\""));
        assert!(html.contains("fill=\"#635BFF\" aria-hidden=\"true\""));
        assert!(!html.contains("fill=\"#0C2451\""));
        assert!(html.contains("Your name and message show on stream."));
        assert!(html.contains("Paid straight to Mira. Ferrocast never sees your card or bank details."));
    }

    #[tokio::test]
    async fn pro_page_renders_images_goal_and_dark_palette_meta() {
        let (_dir, st) = test_state();
        st.db.add_install("inst_pro", "hash").unwrap();
        st.db.add_pro_sub("sub_dark", "monthly", "h", "active", "inst_pro").unwrap();
        let end = now_ms() + 30 * 86_400_000;
        let synced = crate::billing::store::Synced {
            status: "active".into(),
            current_end: Some(end),
            cancel_at_end: Some(false),
        };
        st.db.sync_pro_sub(None, "sub_dark", &synced).unwrap();
        let cfg = TipConfig {
            handle: "nova".into(),
            display_name: "Nova".into(),
            message: "Thanks for watching!".into(),
            razorpay: Some(Provider { page_url: "https://razorpay.me/@nova".into(), ..Provider::default() }),
            kofi: None,
            stripe: None,
        };
        save_page(&st, "inst_pro", &cfg);
        let colours = brand::Colours {
            accent: brand::Rgb(0xff, 0xa4, 0x24),
            background: brand::Rgb(0x0a, 0x0b, 0x0d),
            text: brand::Rgb(0xee, 0xf0, 0xf4),
        };
        st.db.set_tip_colours("inst_pro", Some(colours)).unwrap();
        let banner_sha = "b".repeat(64);
        let avatar_sha = "a".repeat(64);
        st.db.set_tip_image("inst_pro", brand::Kind::Banner, Some(&banner_sha)).unwrap();
        st.db.set_tip_image("inst_pro", brand::Kind::Avatar, Some(&avatar_sha)).unwrap();
        st.db.set_tip_goal("inst_pro", "New mic", 1_000_000, "INR", None).unwrap();

        let (status, _, html) = render(&st, "nova").await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("<meta name=color-scheme content=\"only dark\">"), "{html}");
        assert!(html.contains(&format!("<img class=banner src=\"/t/a/{banner_sha}.webp\"")));
        assert!(html.contains(&format!("<img class=\"avatar rise d2\" src=\"/t/a/{avatar_sha}.webp\"")));
        assert!(html.contains("<div class=\"card goal rise d3\">"));
        assert!(!html.contains("href=\"nova/goal\""));
        assert!(html.contains("<h2>New mic</h2><span class=\"pct num\">0%</span>"));
        assert!(html.contains("₹0 <small>of ₹10,000</small>"));
        assert!(html.contains("role=progressbar"));
    }
}

/// What a tip notice carries. Amounts are minor units with the provider's digit count,
/// or a decimal string (Ko-fi).
struct Notice<'a> {
    provider: &'a str,
    status: &'a str,
    payment_id: &'a str,
    amount_minor: Option<i64>,
    digits: Option<u32>,
    amount: Option<&'a str>,
    currency: &'a str,
    name: &'a str,
    message: &'a str,
    menu_code: Option<&'a str>,
    signed: bool,
    refund_id: Option<&'a str>,
    total_refunded_minor: Option<i64>,
    dedupe: Option<&'a str>,
}

impl<'a> Notice<'a> {
    fn reversal(provider: &'a str, status: &'a str, payment_id: &'a str) -> Notice<'a> {
        Notice {
            provider,
            status,
            payment_id,
            amount_minor: None,
            digits: None,
            amount: None,
            currency: "",
            name: "",
            message: "",
            menu_code: None,
            signed: false,
            refund_id: None,
            total_refunded_minor: None,
            dedupe: None,
        }
    }
}

/// Queues a tip once per (install, provider, payment, status): providers retry and replays
/// of a captured body must not alert twice (R-29). The key is scoped to the install so one
/// streamer's notices can never mark another's as already seen.
fn queue_tip(st: &AppState, install: &str, n: Notice<'_>) -> Response {
    if n.payment_id.is_empty() {
        return StatusCode::OK.into_response();
    }
    let key = match n.dedupe {
        Some(d) => format!("tip:{install}:{}:{}:{}:{d}", n.provider, n.payment_id, n.status),
        None => format!("tip:{install}:{}:{}:{}", n.provider, n.payment_id, n.status),
    };
    // Claim the key first, so two copies delivered at once can't both be queued.
    match st.db.first_time(&key) {
        Ok(true) => {}
        Ok(false) => return StatusCode::OK.into_response(),
        Err(e) => return ApiError::db(e).into_response(),
    }
    // A cloud install has no PC to deliver to: its tips go to the account's bus only, and
    // Paid Menu is hidden in cloud mode (M7).
    let cloud = matches!(st.db.cloud_account_by_install(install), Ok(Some(_)));
    let (matched, is_private) = match menu::request(st, install, &n, cloud, now_ms()) {
        Ok(r) => r,
        Err(e) => {
            // Let the provider's retry try again.
            if let Err(err) = st.db.unsee(&key) {
                tracing::error!(error = %err, "couldn't release a tip's key, so its retry will be ignored");
            }
            return ApiError::db(e).into_response();
        }
    };

    let mut payload = if n.status == "partially_refunded" {
        json!({
            "provider": n.provider,
            "status": n.status,
            "payment_id": n.payment_id,
            "refund_id": n.refund_id,
            "amount_minor": n.amount_minor,
            "total_refunded_minor": n.total_refunded_minor,
            "digits": n.digits,
            "currency": n.currency.to_ascii_uppercase(),
            "name": "",
            "message": "",
            "at": now_ms(),
        })
    } else {
        let name = clean_text(n.name, 40);
        json!({
            "provider": n.provider, "status": n.status, "payment_id": n.payment_id,
            "amount_minor": n.amount_minor, "digits": n.digits, "amount": n.amount, "currency": n.currency.to_ascii_uppercase(),
            "name": if name.is_empty() { "Someone".to_string() } else { name }, "message": clean_text(n.message, 300), "at": now_ms(),
        })
    };
    if let Some(m) = &matched {
        payload["menu"] = json!(m);
    }
    if is_private {
        payload["private"] = json!(true);
    }
    if let Err(e) = if cloud { Ok(()) } else { st.enqueue(install, "tip", &payload) } {
        // Let the provider's retry try again.
        if let Err(err) = st.db.unsee(&key) {
            tracing::error!(error = %err, "couldn't release a tip id after a failed enqueue");
        }
        return e.into_response();
    }
    // Cloud mode: the account's own overlays alert it too (docs/CLOUD.md §7). A cloud install
    // has no PC queue, so a tip the cloud can't take now is given back for the retry.
    if !crate::cloud::ingest::tip(st, install, &payload) {
        if let Err(err) = st.db.unsee(&key) {
            tracing::error!(error = %err, "couldn't release a tip id after a full cloud queue");
        }
        return ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy", "Ferrocast is busy right now.")
            .hint("The payment provider sends this notice again on its own.")
            .into_response();
    }
    // Pro: count it towards the goal page (or take a refunded one back).
    goal::record(st, install, &n);
    recent::record(st, install, &n, is_private);
    StatusCode::OK.into_response()
}

fn verify_hmac_hex(secret: &str, data: &[u8], sig_hex: &str) -> bool {
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else { return false };
    mac.update(data);
    let expected: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    bool::from(expected.as_bytes().ct_eq(sig_hex.trim().to_lowercase().as_bytes()))
}

/// Razorpay signs the raw body with the webhook secret (HMAC-SHA256, hex).
pub fn razorpay_signature_ok(secret: &str, body: &[u8], sig: &str) -> bool {
    verify_hmac_hex(secret, body, sig)
}

/// Stripe: `Stripe-Signature: t=…,v1=…`, HMAC-SHA256 of `t.body`, within five minutes.
pub fn stripe_signature_ok(secret: &str, body: &[u8], header: &str, now_s: i64) -> bool {
    let mut t = None;
    let mut sigs = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => t = v.parse::<i64>().ok(),
            Some(("v1", v)) => sigs.push(v.to_string()),
            _ => {}
        }
    }
    let Some(t) = t else { return false };
    if now_s.abs_diff(t) > 300 {
        return false;
    }
    let mut signed = t.to_string().into_bytes();
    signed.push(b'.');
    signed.extend_from_slice(body);
    sigs.iter().any(|s| verify_hmac_hex(secret, &signed, s))
}

/// How many minor-unit digits a provider uses for `currency` in its amounts. Stripe's
/// documented zero-decimal list, and its special case: ISK, HUF, TWD and UGX are sent in
/// hundredths even though they have no minor unit.
pub fn provider_digits(provider: &str, currency: &str) -> u32 {
    let c = currency.to_ascii_uppercase();
    const ZERO: [&str; 16] = [
        "BIF", "CLP", "DJF", "GNF", "JPY", "KMF", "KRW", "MGA", "PYG", "RWF", "VND", "VUV", "XAF", "XOF", "XPF", "UGX",
    ];
    const THREE: [&str; 5] = ["BHD", "JOD", "KWD", "OMR", "TND"];
    if provider == "stripe" && matches!(c.as_str(), "ISK" | "HUF" | "TWD" | "UGX") {
        return 2;
    }
    if ZERO.contains(&c.as_str()) {
        0
    } else if THREE.contains(&c.as_str()) {
        3
    } else {
        2
    }
}

fn note(entity: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| entity.pointer(&format!("/notes/{k}")).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string()
}

/// Whether a Razorpay payment settles an invoice, as every subscription charge does. A tip
/// page's payments carry `invoice_id: null`.
fn pays_invoice(payment: &Value) -> bool {
    payment["invoice_id"].as_str().is_some_and(|id| !id.is_empty())
}

/// Razorpay notices older than this are refused: the `seen` ids that stop replays are
/// kept for 30 days, so an older captured body can't be replayed past them.
const RAZORPAY_MAX_AGE_S: i64 = 7 * 86_400;

/// `POST /v1/tips/razorpay/{install}`
///
/// Without a pinned link every captured payment on the account is a tip, except one that pays
/// an invoice: Razorpay bills every subscription charge through one (`invoice_id`), so a
/// membership or app sale on the same account never shows on stream. With a pinned link
/// (`plink_…`), only `payment_link.paid` for that link counts: Razorpay's payment entity
/// doesn't say which link it came from, the link event does.
pub async fn razorpay(
    State(st): State<AppState>,
    Path(install): Path<String>,
    headers: HeaderMap,
    Raw(body): Raw,
) -> Response {
    let Some(p) = config_for(&st, &install).and_then(|c| c.razorpay) else {
        return not_set_up("Razorpay");
    };
    let sig = headers.get("x-razorpay-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !razorpay_signature_ok(&p.secret, &body, sig) {
        return bad_signature("this page's webhook secret");
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return bad_json();
    };
    if v["created_at"].as_i64().is_some_and(|t| now_ms() / 1000 - t > RAZORPAY_MAX_AGE_S) {
        return StatusCode::OK.into_response();
    }
    let pay = &v["payload"]["payment"]["entity"];
    let captured = |link_notes: &Value, allow_menu: bool| {
        let raw_currency = pay["currency"].as_str();
        let currency = raw_currency.unwrap_or("INR");
        let pick = |keys: &[&str]| {
            let n = note(pay, keys);
            if n.is_empty() { note(link_notes, keys) } else { n }
        };
        let (name, message) = (pick(&["name", "full_name", "your_name"]), pick(&["message", "msg", "comment"]));
        let item_note = if allow_menu && raw_currency.is_some() {
            let v = note(pay, &["item", "Item"]);
            (!v.is_empty()).then_some(v)
        } else {
            None
        };
        queue_tip(
            &st,
            &install,
            Notice {
                provider: "razorpay",
                status: "captured",
                payment_id: pay["id"].as_str().unwrap_or(""),
                amount_minor: pay["amount"].as_i64(),
                digits: Some(provider_digits("razorpay", currency)),
                amount: None,
                currency,
                name: &name,
                message: &message,
                menu_code: item_note.as_deref(),
                signed: true,
                refund_id: None,
                total_refunded_minor: None,
                dedupe: None,
            },
        )
    };
    match v["event"].as_str().unwrap_or("") {
        "payment.captured" if p.page_id.is_none() && !pays_invoice(pay) => captured(&Value::Null, true),
        "payment_link.paid" => {
            let link = &v["payload"]["payment_link"]["entity"];
            match &p.page_id {
                Some(want) if link["id"].as_str() != Some(want.as_str()) => StatusCode::OK.into_response(),
                _ => captured(&link.clone(), false),
            }
        }
        // Full refunds reverse everywhere. Partial ones only matter to a menu's request list: the
        // PC knows which payments those are, however long ago they were.
        "refund.processed" if pay["status"] == "refunded" => {
            let id = v["payload"]["refund"]["entity"]["payment_id"].as_str().or(pay["id"].as_str()).unwrap_or("");
            queue_tip(&st, &install, Notice::reversal("razorpay", "refunded", id))
        }
        "refund.processed" if v["payload"]["refund"]["entity"]["status"].as_str() != Some("failed") => {
            let refund = &v["payload"]["refund"]["entity"];
            let id = refund["payment_id"].as_str().or(pay["id"].as_str()).unwrap_or("");
            match st.db.has_tip_menu(&install) {
                Ok(true) => {}
                Ok(false) => return StatusCode::OK.into_response(),
                Err(e) => return ApiError::db(e).into_response(),
            }
            let refund_id = refund["id"].as_str().filter(|s| !s.is_empty());
            let amount_minor = refund["amount"].as_i64().filter(|a| *a > 0);
            let total_refunded_minor = pay["amount_refunded"].as_i64().filter(|a| *a > 0);
            let currency = refund["currency"].as_str().or(pay["currency"].as_str()).unwrap_or("");
            let digits = (!currency.is_empty()).then(|| provider_digits("razorpay", currency));
            let dedupe = refund_id.map(str::to_string).or_else(|| amount_minor.map(|a| format!("amt:{a}")));
            queue_tip(
                &st,
                &install,
                Notice {
                    refund_id,
                    amount_minor,
                    total_refunded_minor,
                    digits,
                    currency,
                    dedupe: dedupe.as_deref(),
                    ..Notice::reversal("razorpay", "partially_refunded", id)
                },
            )
        }
        "payment.dispute.created" => {
            let id = v["payload"]["dispute"]["entity"]["payment_id"].as_str().unwrap_or("");
            queue_tip(&st, &install, Notice::reversal("razorpay", "disputed", id))
        }
        _ => StatusCode::OK.into_response(),
    }
}

fn not_set_up(provider: &str) -> Response {
    ApiError::new(StatusCode::NOT_FOUND, "not_set_up", format!("No {provider} tips are set up for this address."))
        .hint("Copy the webhook address again from the Tips screen in Ferrocast.")
        .into_response()
}

fn bad_signature(what: &str) -> Response {
    ApiError::new(StatusCode::UNAUTHORIZED, "bad_signature", format!("The notice isn't signed with {what}."))
        .hint("Paste the same secret in Ferrocast that the provider shows for this webhook.")
        .into_response()
}

fn bad_json() -> Response {
    ApiError::new(StatusCode::BAD_REQUEST, "bad_json", "The notice isn't JSON.").into_response()
}

#[derive(Debug, Deserialize)]
pub struct KofiForm {
    data: String,
}

/// `POST /v1/tips/kofi/{install}`: Ko-fi posts a form with a `data` JSON field holding its
/// verification token.
pub async fn kofi(State(st): State<AppState>, Path(install): Path<String>, Raw(body): Raw) -> Response {
    let Some(p) = config_for(&st, &install).and_then(|c| c.kofi) else {
        return not_set_up("Ko-fi");
    };
    let Ok(form) = serde_urlencoded_data(&body) else {
        return ApiError::new(StatusCode::BAD_REQUEST, "bad_form", "Ko-fi's form is missing its data field.")
            .into_response();
    };
    let Ok(v) = serde_json::from_str::<Value>(&form.data) else {
        return ApiError::new(StatusCode::BAD_REQUEST, "bad_json", "Ko-fi's data isn't JSON.").into_response();
    };
    let token = v["verification_token"].as_str().unwrap_or("");
    if !bool::from(token.as_bytes().ct_eq(p.secret.as_bytes())) {
        return ApiError::new(StatusCode::UNAUTHORIZED, "bad_token", "The Ko-fi verification token doesn't match.")
            .hint("Copy the verification token from Ko-fi's webhook settings into Ferrocast.")
            .into_response();
    }
    if !matches!(v["type"].as_str(), Some("Donation" | "Subscription")) {
        return StatusCode::OK.into_response();
    }
    // Ko-fi's "send a test" uses this fixed id; it only alerts while test mode is on.
    let id = v["kofi_transaction_id"].as_str().or(v["message_id"].as_str()).unwrap_or("");
    if id == KOFI_TEST_ID && !p.test_mode {
        return StatusCode::OK.into_response();
    }
    // Ko-fi lets supporters hide their message; then only the amount shows.
    let public = v["is_public"].as_bool().unwrap_or(true);
    queue_tip(
        &st,
        &install,
        Notice {
            provider: "ko_fi",
            status: "captured",
            payment_id: id,
            amount_minor: None,
            digits: None,
            amount: Some(v["amount"].as_str().unwrap_or("0")),
            currency: v["currency"].as_str().unwrap_or("USD"),
            name: if public { v["from_name"].as_str().unwrap_or("") } else { "" },
            message: if public { v["message"].as_str().unwrap_or("") } else { "" },
            menu_code: None,
            signed: false,
            refund_id: None,
            total_refunded_minor: None,
            dedupe: None,
        },
    )
}

const KOFI_TEST_ID: &str = "00000000-1111-2222-3333-444444444444";

fn serde_urlencoded_data(body: &[u8]) -> Result<KofiForm, ()> {
    url::form_urlencoded::parse(body)
        .find(|(k, _)| k == "data")
        .map(|(_, v)| KofiForm { data: v.into_owned() })
        .ok_or(())
}

/// `POST /v1/tips/stripe/{install}`
pub async fn stripe(
    State(st): State<AppState>,
    Path(install): Path<String>,
    headers: HeaderMap,
    Raw(body): Raw,
) -> Response {
    let Some(p) = config_for(&st, &install).and_then(|c| c.stripe) else {
        return not_set_up("Stripe");
    };
    let header = headers.get("stripe-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !stripe_signature_ok(&p.secret, &body, header, now_ms() / 1000) {
        return bad_signature("this link's webhook secret");
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return bad_json();
    };
    if v["livemode"].as_bool() == Some(false) && !p.test_mode {
        return StatusCode::OK.into_response();
    }
    let obj = &v["data"]["object"];
    let intent = obj["payment_intent"].as_str().unwrap_or("");
    match v["type"].as_str().unwrap_or("") {
        "checkout.session.completed" | "checkout.session.async_payment_succeeded"
            if obj["payment_status"] == "paid" =>
        {
            if let Some(want) = &p.page_id
                && obj["payment_link"].as_str() != Some(want.as_str())
            {
                return StatusCode::OK.into_response(); // a sale, not a tip
            }
            let raw_currency = obj["currency"].as_str();
            let currency = raw_currency.unwrap_or("usd").to_uppercase();
            let menu_code = raw_currency.and_then(|_| obj["client_reference_id"].as_str());
            let field = |key: &str| {
                obj["custom_fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|f| f["key"].as_str().is_some_and(|k| k.contains(key)))
                    .and_then(|f| f["text"]["value"].as_str())
                    .unwrap_or("")
                    .to_string()
            };
            let (name, message) = (field("name"), field("message"));
            queue_tip(
                &st,
                &install,
                Notice {
                    provider: "stripe",
                    status: "captured",
                    // Refunds name the payment intent, so it's the only key that can match them.
                    payment_id: intent,
                    amount_minor: obj["amount_total"].as_i64(),
                    digits: Some(provider_digits("stripe", &currency)),
                    amount: None,
                    currency: &currency,
                    name: &name,
                    message: &message,
                    menu_code,
                    signed: true,
                    refund_id: None,
                    total_refunded_minor: None,
                    dedupe: None,
                },
            )
        }
        // `charge.refunded` also fires for partial refunds; full refunds reverse everywhere,
        // partial ones are passed on to installs with a menu (as for Razorpay above).
        "charge.refunded" if obj["refunded"].as_bool() == Some(true) => {
            queue_tip(&st, &install, Notice::reversal("stripe", "refunded", intent))
        }
        "charge.refunded" if obj["refunded"].as_bool() == Some(false) => {
            match st.db.has_tip_menu(&install) {
                Ok(true) => {}
                Ok(false) => return StatusCode::OK.into_response(),
                Err(e) => return ApiError::db(e).into_response(),
            }
            let total_refunded_minor = obj["amount_refunded"].as_i64().filter(|a| *a > 0);
            let currency = obj["currency"].as_str().unwrap_or("");
            let digits = (!currency.is_empty()).then(|| provider_digits("stripe", currency));
            let dedupe = v["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| total_refunded_minor.map(|a| format!("amt:{a}")));
            queue_tip(
                &st,
                &install,
                Notice {
                    total_refunded_minor,
                    digits,
                    currency,
                    dedupe: dedupe.as_deref(),
                    ..Notice::reversal("stripe", "partially_refunded", intent)
                },
            )
        }
        // Inquiries ("warning_…") take no money; only a real dispute reverses. A dispute the
        // streamer later wins isn't added back: goals stay on the safe side.
        "charge.dispute.created" if !obj["status"].as_str().is_some_and(|s| s.starts_with("warning_")) => {
            queue_tip(&st, &install, Notice::reversal("stripe", "disputed", intent))
        }
        _ => StatusCode::OK.into_response(),
    }
}

#[cfg(test)]
pub(crate) fn sign_hex(secret: &str, data: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac takes any key");
    mac.update(data);
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}
