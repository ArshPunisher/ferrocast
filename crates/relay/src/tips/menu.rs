//! Pro Paid Menu (docs/plan/PAID-MENU.md): fixed items viewers can request on the tip page.
//!
//! `tip_menu(install_id, items, updated_at)` stores `{ last_code, items }` as JSON, where
//! each item carries its code (`M1`..), kind (`ask` | `sound`), title, price in whole
//! smallest units, 3-letter currency, optional `ask` prompt, `on` flag, and any recent
//! pre-change prices valid for 15 minutes (M2). Codes are assigned by the relay and never
//! reused: 30 days after Pro ends the items go, but the row stays with its `last_code`.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::goal::{self, decimal_minor, digits, money, rescale};
use super::{Body, Notice, RAZORPAY_SVG, STRIPE_SVG, TipConfig, clean_text, esc, provider_digits};
use crate::billing::gate::require_pro;
use crate::db::Db;
use crate::{ApiError, AppState, now_ms};

/// Migration 22's table.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tip_menu (install_id TEXT PRIMARY KEY, items TEXT NOT NULL, updated_at INTEGER NOT NULL, lapsed_at INTEGER);
";

pub const MAX_ITEMS: usize = 20;
pub const TITLE_MAX: usize = 60;
pub const ASK_MAX: usize = 80;
pub const AMOUNT_MAX: i64 = goal::TARGET_MAX;
/// An item's previous price stays valid this long after a price change (M2).
pub const PRICE_GRACE_MS: i64 = 15 * 60_000;
const MAX_PREV_PRICES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Ask,
    Sound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuItem {
    pub code: String,
    pub kind: Kind,
    pub title: String,
    pub amount: i64,
    pub currency: String,
    pub ask: Option<String>,
    pub on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PrevPrice {
    amount: i64,
    until: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredItem {
    code: String,
    kind: Kind,
    title: String,
    amount: i64,
    currency: String,
    #[serde(default)]
    ask: Option<String>,
    on: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prev_prices: Vec<PrevPrice>,
}

impl StoredItem {
    fn public(&self) -> MenuItem {
        MenuItem {
            code: self.code.clone(),
            kind: self.kind,
            title: self.title.clone(),
            amount: self.amount,
            currency: self.currency.clone(),
            ask: match self.kind {
                Kind::Ask => Some(self.ask.clone().unwrap_or_default()),
                Kind::Sound => None,
            },
            on: self.on,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredMenu {
    #[serde(default)]
    last_code: u32,
    #[serde(default)]
    pages: Pages,
    #[serde(default)]
    items: Vec<StoredItem>,
}

/// The one currency each provider's page charges in. A link only carries a number, so ¥500 on a
/// rupee page would ask for ₹500: an item gets a button only where its currency is the page's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pages {
    #[serde(default = "inr")]
    pub razorpay: Option<String>,
    /// Not known until the streamer says: Stripe pages come in every currency.
    #[serde(default)]
    pub stripe: Option<String>,
}

#[expect(clippy::unnecessary_wraps, reason = "serde's default for an Option field")]
fn inr() -> Option<String> {
    Some("INR".into())
}

impl Default for Pages {
    fn default() -> Self {
        Self { razorpay: inr(), stripe: None }
    }
}

fn currency_code(s: &str) -> Result<String, ApiError> {
    let c = s.trim().to_ascii_uppercase();
    if c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()) {
        Ok(c)
    } else {
        Err(invalid("currency must be a 3-letter code like INR or USD."))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MenuView {
    pub pages: Pages,
    pub items: Vec<MenuItem>,
    pub updated_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct MenuBody {
    /// Left out: stays as it is.
    #[serde(default)]
    pages: Option<Pages>,
    items: Vec<ItemInput>,
}

#[derive(Debug, Deserialize)]
struct ItemInput {
    #[serde(default)]
    code: Option<String>,
    kind: String,
    title: String,
    amount: i64,
    currency: String,
    #[serde(default)]
    ask: Option<String>,
    on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MenuMatch {
    pub code: String,
    pub kind: Kind,
    pub title: String,
    pub amount: i64,
    pub currency: String,
}

fn invalid(m: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid", m)
}

fn prune_prev(prev: Vec<PrevPrice>, current_amount: i64, now: i64) -> Vec<PrevPrice> {
    let mut active: Vec<PrevPrice> =
        prev.into_iter().filter(|p| p.until > now && p.amount > 0 && p.amount < current_amount).collect();
    // Sort lowest amount first, then latest expiry first so dominated prices drop cleanly.
    active.sort_by(|a, b| a.amount.cmp(&b.amount).then_with(|| b.until.cmp(&a.until)));
    let mut out: Vec<PrevPrice> = Vec::new();
    let mut best_until = i64::MIN;
    for p in active {
        if p.until > best_until {
            best_until = p.until;
            out.push(p);
        }
    }
    if out.len() > MAX_PREV_PRICES {
        let drop_n = out.len() - MAX_PREV_PRICES;
        out.drain(..drop_n);
    }
    out
}

impl Db {
    fn stored_menu(&self, install: &str) -> rusqlite::Result<Option<(StoredMenu, i64)>> {
        self.c()
            .query_row("SELECT items, updated_at FROM tip_menu WHERE install_id = ?1", [install], |r| {
                let raw: String = r.get(0)?;
                let menu = serde_json::from_str(&raw).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
                })?;
                Ok((menu, r.get(1)?))
            })
            .optional()
    }

    /// Whether this install ever had a menu.
    pub(super) fn has_tip_menu(&self, install: &str) -> rusqlite::Result<bool> {
        self.c().query_row("SELECT EXISTS(SELECT 1 FROM tip_menu WHERE install_id = ?1)", [install], |r| r.get(0))
    }

    /// Reads an install's menu items (`None` if not set yet).
    pub fn tip_menu(&self, install: &str) -> rusqlite::Result<Option<MenuView>> {
        Ok(self.stored_menu(install)?.map(|(menu, updated_at)| MenuView {
            pages: menu.pages,
            items: menu.items.iter().map(StoredItem::public).collect(),
            updated_at: Some(updated_at),
        }))
    }

    fn save_menu(
        &self,
        install: &str,
        incoming: Vec<ItemInput>,
        pages: Option<Pages>,
        now: i64,
    ) -> Result<MenuView, ApiError> {
        if incoming.len() > MAX_ITEMS {
            return Err(invalid(format!("The menu can have at most {MAX_ITEMS} items.")));
        }
        let mut c = self.c();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(ApiError::db)?;
        let existing_raw: Option<String> = tx
            .query_row("SELECT items FROM tip_menu WHERE install_id = ?1", [install], |r| r.get(0))
            .optional()
            .map_err(ApiError::db)?;
        let existing = match existing_raw {
            Some(raw) => serde_json::from_str::<StoredMenu>(&raw).map_err(|e| {
                tracing::error!(error = %e, "stored tip_menu JSON is unreadable");
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "storage", "The menu couldn't be read right now.")
            })?,
            None => StoredMenu::default(),
        };

        let next = |c: u32| c.checked_add(1).ok_or_else(|| invalid("No more item codes are available."));
        let mut next_code = existing.last_code;
        let mut seen_codes = std::collections::HashSet::new();
        let mut out = Vec::with_capacity(incoming.len());

        for item in incoming {
            let kind = match item.kind.trim() {
                "ask" => Kind::Ask,
                "sound" => Kind::Sound,
                _ => return Err(invalid("Each item's kind must be \"ask\" or \"sound\".")),
            };
            let title = clean_text(&item.title, usize::MAX);
            if title.is_empty() || title.chars().count() > TITLE_MAX {
                return Err(invalid(format!("Each item's title must be 1 to {TITLE_MAX} characters.")));
            }
            if !(1..=AMOUNT_MAX).contains(&item.amount) {
                return Err(invalid(
                    "Each item's amount must be a whole number above 0 in the currency's smallest unit.",
                ));
            }
            let currency = currency_code(&item.currency)?;
            // Card networks take these only in steps of ten, so the exact price couldn't be paid.
            if digits(&currency) == 3 && item.amount % 10 != 0 {
                return Err(invalid(format!("A price in {currency} must end in 0, like 1.500.")));
            }
            let ask = match kind {
                Kind::Ask => {
                    let cleaned = clean_text(item.ask.as_deref().unwrap_or(""), usize::MAX);
                    if cleaned.chars().count() > ASK_MAX {
                        return Err(invalid(format!("The ask prompt can be up to {ASK_MAX} characters.")));
                    }
                    Some(cleaned)
                }
                Kind::Sound => {
                    let cleaned = clean_text(item.ask.as_deref().unwrap_or(""), usize::MAX);
                    if !cleaned.is_empty() {
                        return Err(invalid("ask is only used for \"ask\" items."));
                    }
                    None
                }
            };

            let code_in = item.code.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let (code, prev_prices) = match code_in {
                Some(c_str) => {
                    let Some(prev) = existing.items.iter().find(|p| p.code == c_str) else {
                        return Err(invalid(format!("Unknown menu item code \"{c_str}\".")));
                    };
                    if !seen_codes.insert(prev.code.clone()) {
                        return Err(invalid(format!("Duplicate menu item code \"{}\".", prev.code)));
                    }
                    // Someone may be paying for the Ask right now: as a Sound under the same code,
                    // what they wrote would be shown. A new kind is a new item.
                    if prev.kind == kind {
                        let mut prices = if prev.currency == currency { prev.prev_prices.clone() } else { Vec::new() };
                        // Only a price that was on the page: nobody can be paying one that was hidden.
                        if prev.on && prev.currency == currency && prev.amount != item.amount {
                            prices.push(PrevPrice { amount: prev.amount, until: now + PRICE_GRACE_MS });
                        }
                        (prev.code.clone(), prune_prev(prices, item.amount, now))
                    } else {
                        next_code = next(next_code)?;
                        (format!("M{next_code}"), Vec::new())
                    }
                }
                None => {
                    next_code = next(next_code)?;
                    (format!("M{next_code}"), Vec::new())
                }
            };

            out.push(StoredItem { code, kind, title, amount: item.amount, currency, ask, on: item.on, prev_prices });
        }

        let pages = match pages {
            Some(p) => Pages {
                razorpay: p.razorpay.as_deref().map(currency_code).transpose()?,
                stripe: p.stripe.as_deref().map(currency_code).transpose()?,
            },
            None => existing.pages,
        };
        let stored = StoredMenu { last_code: next_code, pages, items: out };
        let json = serde_json::to_string(&stored).map_err(|e| {
            tracing::error!(error = %e, "couldn't encode tip_menu");
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage",
                "The relay couldn't save that. Try again shortly.",
            )
        })?;
        tx.execute(
            "INSERT INTO tip_menu(install_id, items, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(install_id) DO UPDATE SET items = excluded.items, updated_at = excluded.updated_at,
               lapsed_at = NULL",
            params![install, json, now],
        )
        .map_err(ApiError::db)?;
        tx.commit().map_err(ApiError::db)?;
        Ok(MenuView {
            items: stored.items.iter().map(StoredItem::public).collect(),
            pages: stored.pages,
            updated_at: Some(now),
        })
    }
}

/// `GET /v1/pro/tips/menu`
pub async fn get_menu(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let ctx = require_pro(&st, &headers).await?;
    let view = st.db.tip_menu(&ctx.install).map_err(ApiError::db)?.unwrap_or(MenuView {
        pages: Pages::default(),
        items: Vec::new(),
        updated_at: None,
    });
    Ok(axum::Json(view).into_response())
}

/// `PUT /v1/pro/tips/menu { items: [...] }`
pub async fn put_menu(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Body<MenuBody>, ApiError>,
) -> Result<Response, ApiError> {
    let ctx = require_pro(&st, &headers).await?;
    let Body(b) = body?;
    let view = st.db.save_menu(&ctx.install, b.items, b.pages, now_ms())?;
    Ok(axum::Json(view).into_response())
}

// ── Webhook matching (M2, M4) ────────────────────────────────────────────────────────

/// `M1`, `M2`..: what our own links carry. Anything else in that field is the streamer's.
fn is_code(s: &str) -> bool {
    s.strip_prefix('M').is_some_and(|n| (1..=10).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// What a notice asks for, and whether the viewer's words must stay off the stream (M8).
///
/// Someone who paid too little, or just after the item was removed, still typed their game id
/// into a box that said it was for the streamer. So the words are private whenever the code
/// isn't a sound's, matched or not. An unreadable menu leaves a plain tip; a database that is busy
/// is an error, so the provider sends the notice again instead of the request being lost.
pub(super) fn request(
    st: &AppState,
    install: &str,
    n: &Notice<'_>,
    cloud: bool,
    now: i64,
) -> rusqlite::Result<(Option<MenuMatch>, bool)> {
    if !n.signed || n.status != "captured" {
        return Ok((None, false));
    }
    let Some(code) = n.menu_code.map(str::trim).filter(|c| is_code(c)) else { return Ok((None, false)) };
    let menu = match st.db.stored_menu(install) {
        Ok(Some((menu, _))) => menu,
        Ok(None) => return Ok((None, true)),
        Err(e @ rusqlite::Error::FromSqlConversionFailure(..)) => {
            tracing::error!(error = %e, "stored tip_menu JSON is unreadable");
            return Ok((None, true));
        }
        Err(e) => return Err(e),
    };
    let item = menu.items.iter().find(|i| i.code == code);
    let private = item.is_none_or(|i| i.kind == Kind::Ask);
    // Cloud mode has no PC to keep the request, and without Pro there is no menu (M7, M9).
    let open = !cloud && super::install_is_pro(st, install);
    Ok((item.filter(|i| open && i.on).and_then(|i| match_item(i, n, now)), private))
}

fn match_item(item: &StoredItem, n: &Notice<'_>, now: i64) -> Option<MenuMatch> {
    if !n.currency.eq_ignore_ascii_case(&item.currency) {
        return None;
    }
    let want = digits(&item.currency);
    let paid_minor = match (n.amount_minor, n.digits, n.amount) {
        (Some(m), Some(d), _) => rescale(m, d, want),
        (_, _, Some(dec)) => decimal_minor(dec, want),
        _ => None,
    }
    .filter(|p| *p > 0)?;
    let matched_price = if paid_minor >= item.amount {
        Some(item.amount)
    } else {
        item.prev_prices.iter().filter(|p| now <= p.until && paid_minor >= p.amount).map(|p| p.amount).max()
    }?;
    Some(MenuMatch {
        code: item.code.clone(),
        kind: item.kind,
        title: item.title.clone(),
        amount: matched_price,
        currency: item.currency.clone(),
    })
}

// ── Per-item provider URLs (M1) ──────────────────────────────────────────────────────

pub(super) fn major_amount(minor: i64, currency: &str) -> String {
    let d = digits(currency);
    if d == 0 {
        return minor.to_string();
    }
    let scale = 10i64.pow(d);
    let (whole, frac) = (minor / scale, minor % scale);
    if frac == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{:0width$}", frac, width = usize::try_from(d).unwrap_or(2))
    }
}

fn replace_query(base: &str, host: &str, params: &[(&str, String)]) -> Option<String> {
    let mut u = url::Url::parse(base.trim()).ok()?;
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.host_str() != Some(host)
        || u.path().trim_matches('/').is_empty()
    {
        return None;
    }
    let existing: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !params.iter().any(|(pk, _)| pk.eq_ignore_ascii_case(k)))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut q = u.query_pairs_mut();
        q.clear();
        for (k, v) in existing {
            q.append_pair(&k, &v);
        }
        for (k, v) in params {
            q.append_pair(k, v);
        }
    }
    Some(u.to_string())
}

pub fn stripe_link(base: &str, item: &MenuItem) -> Option<String> {
    let scaled = rescale(item.amount, digits(&item.currency), provider_digits("stripe", &item.currency))?;
    replace_query(
        base,
        "buy.stripe.com",
        &[("client_reference_id", item.code.clone()), ("prefilled_amount", scaled.to_string())],
    )
}

pub fn razorpay_link(base: &str, item: &MenuItem) -> Option<String> {
    replace_query(
        base,
        "pages.razorpay.com",
        &[("item", item.code.clone()), ("amount", major_amount(item.amount, &item.currency))],
    )
}

// ── Public tip page section and sheets ───────────────────────────────────────────────

fn provider_buttons(cfg: &TipConfig, pages: &Pages, item: &MenuItem) -> String {
    let mut out = String::new();
    let charges = |page: &Option<String>| page.as_deref() == Some(item.currency.as_str());
    let title = esc(&item.title);
    for (href, svg, label, hint, provider_name) in [
        (
            // With a Payment Link id set only that link's payments count, and it carries no code.
            cfg.razorpay
                .as_ref()
                .filter(|p| p.page_id.is_none() && charges(&pages.razorpay))
                .and_then(|p| razorpay_link(&p.page_url, item)),
            RAZORPAY_SVG,
            "UPI or card",
            "Razorpay",
            "Razorpay",
        ),
        (
            cfg.stripe.as_ref().filter(|_| charges(&pages.stripe)).and_then(|p| stripe_link(&p.page_url, item)),
            STRIPE_SVG,
            "Card",
            "Stripe",
            "Stripe",
        ),
    ] {
        if let Some(href) = href {
            let cls = if out.is_empty() { "way main" } else { "way" };
            out.push_str(&format!(
                "<a class=\"{cls}\" href=\"{}\" rel=\"noopener noreferrer\" aria-label=\"Request {title} with {provider_name}\">\
                 <span class=logo aria-hidden=\"true\">{svg}</span>\
                 <span class=way-text><b>{label}</b><span class=way-hint>{hint}</span></span>\
                 <span class=arr aria-hidden=\"true\">→</span></a>",
                esc(&href)
            ));
        }
    }
    out
}

/// The Menu card and one popover sheet per active item (`""` when empty or unreadable).
pub(super) fn section(st: &AppState, install: &str, cfg: &TipConfig) -> String {
    let (items, pages) = match st.db.tip_menu(install) {
        Ok(Some(v)) => (v.items, v.pages),
        Ok(None) => return String::new(),
        Err(e) => {
            tracing::warn!(error = %e, "couldn't read tip menu for page");
            return String::new();
        }
    };
    let active: Vec<&MenuItem> = items.iter().filter(|i| i.on).collect();
    if active.is_empty() {
        return String::new();
    }
    let mut cards = String::new();
    let mut sheets = String::new();
    for item in active {
        let code = esc(&item.code);
        let sheet_id = format!("sheet-{code}");
        let title_id = format!("sheet-{code}-t");
        let title = esc(&item.title);
        let price = esc(&money(item.amount, &item.currency));
        let buttons = provider_buttons(cfg, &pages, item);
        let available = !buttons.is_empty();
        let act = if available {
            "<span class=menu-act>Request</span>"
        } else {
            "<span class=\"menu-act off\">Not available</span>"
        };
        cards.push_str(&format!(
            "<button type=button class=menu-item popovertarget=\"{sheet_id}\">\
             <span class=menu-main><b class=menu-title>{title}</b></span>\
             <span class=menu-side><span class=\"menu-price num\">{price}</span>{act}</span>\
             </button>"
        ));
        let ask = match item.kind {
            Kind::Ask => item
                .ask
                .as_deref()
                .filter(|a| !a.is_empty())
                .map(|a| format!("<p class=sheet-ask>{}</p>", esc(a)))
                .unwrap_or_default(),
            Kind::Sound => String::new(),
        };
        // The page says messages show on stream; an Ask's don't (M8).
        let note = match item.kind {
            Kind::Ask => "Your message is private. The streamer may say no.",
            Kind::Sound => "The streamer may say no.",
        };
        let action_area = if available {
            format!("<div class=ways>{buttons}</div>")
        } else {
            "<p class=sheet-unavailable>Not available</p>".to_string()
        };
        sheets.push_str(&format!(
            "<div id=\"{sheet_id}\" class=sheet popover role=dialog aria-labelledby=\"{title_id}\">\
             <div class=sheet-top>\
               <div class=sheet-head><h3 id=\"{title_id}\">{title}</h3><p class=\"sheet-price num\">{price}</p></div>\
               <button type=button class=sheet-close popovertarget=\"{sheet_id}\" popovertargetaction=hide aria-label=\"Close\">×</button>\
             </div>\
             {ask}{action_area}\
             <p class=sheet-note>{note}</p>\
             </div>"
        ));
    }
    format!(
        "<section class=\"card menu rise d3\" aria-labelledby=menu-h><h2 id=menu-h>Menu</h2><div class=menu-list>{cards}</div></section>{sheets}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(code: &str, amount: i64, currency: &str) -> MenuItem {
        MenuItem {
            code: code.into(),
            kind: Kind::Ask,
            title: "Play one round".into(),
            amount,
            currency: currency.into(),
            ask: Some("Your game ID".into()),
            on: true,
        }
    }

    #[test]
    fn builds_provider_links_with_url_and_keeps_existing_query() {
        let m1 = item("M1", 20_000, "INR");
        assert_eq!(
            stripe_link("https://buy.stripe.com/test_abc?locale=en&prefilled_amount=999", &m1).as_deref(),
            Some("https://buy.stripe.com/test_abc?locale=en&client_reference_id=M1&prefilled_amount=20000")
        );
        assert_eq!(
            razorpay_link("https://pages.razorpay.com/pl_abc/view?utm_source=yt&item=old", &m1).as_deref(),
            Some("https://pages.razorpay.com/pl_abc/view?utm_source=yt&item=M1&amount=200")
        );

        // Links that cannot carry a menu return None.
        assert_eq!(razorpay_link("https://razorpay.me/@nova", &m1), None);
        assert_eq!(razorpay_link("https://rzp.io/l/nova", &m1), None);
        assert_eq!(razorpay_link("https://pages.razorpay.com/", &m1), None);
        assert_eq!(razorpay_link("http://pages.razorpay.com/pl_abc", &m1), None);
        assert_eq!(stripe_link("https://buy.stripe.com/", &m1), None);

        // Zero-decimal, three-decimal, and Stripe UGX hundredths.
        let jpy = item("M2", 500, "JPY");
        assert_eq!(
            stripe_link("https://buy.stripe.com/test_abc", &jpy).as_deref(),
            Some("https://buy.stripe.com/test_abc?client_reference_id=M2&prefilled_amount=500")
        );
        assert_eq!(
            razorpay_link("https://pages.razorpay.com/pl_abc/view", &jpy).as_deref(),
            Some("https://pages.razorpay.com/pl_abc/view?item=M2&amount=500")
        );
        let kwd = item("M3", 1_500, "KWD");
        assert_eq!(
            stripe_link("https://buy.stripe.com/test_abc", &kwd).as_deref(),
            Some("https://buy.stripe.com/test_abc?client_reference_id=M3&prefilled_amount=1500")
        );
        assert_eq!(
            razorpay_link("https://pages.razorpay.com/pl_abc/view", &kwd).as_deref(),
            Some("https://pages.razorpay.com/pl_abc/view?item=M3&amount=1.500")
        );
        let ugx = item("M4", 5_000, "UGX");
        assert_eq!(
            stripe_link("https://buy.stripe.com/test_abc", &ugx).as_deref(),
            Some("https://buy.stripe.com/test_abc?client_reference_id=M4&prefilled_amount=500000")
        );
    }

    #[test]
    fn codes_never_reuse_and_old_prices_prune_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("relay.db")).unwrap();
        let inp = |code: Option<&str>, amount: i64| ItemInput {
            code: code.map(str::to_string),
            kind: "ask".into(),
            title: "Round".into(),
            amount,
            currency: "inr".into(),
            ask: Some("ID".into()),
            on: true,
        };
        let v = db.save_menu("i1", vec![inp(None, 20_000), inp(None, 30_000)], None, 1_000).unwrap();
        assert_eq!(v.items.iter().map(|i| i.code.as_str()).collect::<Vec<_>>(), ["M1", "M2"]);
        // Delete M2, update M1's price, add a new item -> gets M3, not M2.
        let v = db.save_menu("i1", vec![inp(Some("M1"), 50_000), inp(None, 40_000)], None, 2_000).unwrap();
        assert_eq!(v.items.iter().map(|i| i.code.as_str()).collect::<Vec<_>>(), ["M1", "M3"]);
        // Delete everything, then add -> gets M4.
        let v = db.save_menu("i1", vec![], None, 3_000).unwrap();
        assert!(v.items.is_empty());
        let v = db.save_menu("i1", vec![inp(None, 10_000)], None, 4_000).unwrap();
        assert_eq!(v.items[0].code, "M4");
    }

    #[test]
    fn a_price_that_was_hidden_is_never_a_way_in() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("r.db")).unwrap();
        let put = |code: Option<&str>, amount: i64, on: bool, now: i64| {
            let item: ItemInput = serde_json::from_value(serde_json::json!({
                "code": code, "kind": "ask", "title": "Duo", "amount": amount, "currency": "INR", "ask": "ID", "on": on
            }))
            .unwrap();
            db.save_menu("i1", vec![item], None, now).unwrap();
            db.stored_menu("i1").unwrap().unwrap().0.items.remove(0).prev_prices
        };
        assert!(put(None, 100, false, 1_000).is_empty());
        assert!(put(Some("M1"), 500_000, true, 2_000).is_empty(), "the draft price was never on the page");
        assert_eq!(put(Some("M1"), 600_000, true, 3_000).len(), 1);
    }
}
