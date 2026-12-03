//! Kick's public REST API. Token refresh needs the app's client secret, which lives only
//! on the relay (R-46), so refreshing is a callback the engine wires to the relay.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{EVENTS, KickError, now_ms};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KickTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
}

impl KickTokens {
    pub fn needs_refresh(&self, now: i64) -> bool {
        now >= self.expires_at - 300_000
    }
}

pub type RefreshFuture = Pin<Box<dyn Future<Output = Result<KickTokens, KickError>> + Send>>;
type Refresher = Arc<dyn Fn(String) -> RefreshFuture + Send + Sync>;
type OnTokens = Arc<dyn Fn(&KickTokens) -> Result<(), String> + Send + Sync>;

pub struct KickApi {
    http: reqwest::Client,
    base: String,
    tokens: Mutex<KickTokens>,
    refresher: Refresher,
    on_tokens: OnTokens,
    /// The newest tokens couldn't be saved: tried again at every use (the saved refresh token
    /// is the one already spent).
    unsaved: AtomicBool,
    /// When saving was last retried while `unsaved`: not again for a while, so a locked Keychain isn't
    /// asked, under the token lock, at every call.
    last_save_try: std::sync::Mutex<Option<std::time::Instant>>,
}

impl fmt::Debug for KickApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KickApi").field("base", &self.base).finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KickUser {
    pub id: String,
    pub name: String,
    pub avatar_url: Option<String>,
}

impl KickApi {
    pub fn new(base: &str, tokens: KickTokens, refresher: Refresher, on_tokens: OnTokens) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("Ferrocast/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default();
        KickApi {
            http,
            base: base.trim_end_matches('/').to_string(),
            tokens: Mutex::new(tokens),
            refresher,
            on_tokens,
            unsaved: AtomicBool::new(false),
            last_save_try: std::sync::Mutex::new(None),
        }
    }

    async fn access(&self) -> Result<String, KickError> {
        let mut t = self.tokens.lock().await;
        if t.needs_refresh(now_ms()) {
            *t = self.refresh_locked(&t).await?;
        } else {
            self.save_again(&t);
        }
        Ok(t.access_token.clone())
    }

    async fn refresh_after_401(&self, seen: &str) -> Result<String, KickError> {
        let mut t = self.tokens.lock().await;
        if t.access_token != seen {
            self.save_again(&t);
            return Ok(t.access_token.clone());
        }
        *t = self.refresh_locked(&t).await?;
        Ok(t.access_token.clone())
    }

    async fn refresh_locked(&self, current: &KickTokens) -> Result<KickTokens, KickError> {
        let fresh = (self.refresher)(current.refresh_token.clone()).await?;
        // The relay already spent the old refresh token with Kick: the new tokens are used even
        // when saving them failed (a keychain hiccup), else the next refresh would sign out for
        // good; saving is tried again at every use.
        self.save(&fresh);
        Ok(fresh)
    }

    fn save(&self, t: &KickTokens) {
        match (self.on_tokens)(t) {
            Ok(()) => self.unsaved.store(false, Ordering::Release),
            Err(e) => {
                if !self.unsaved.swap(true, Ordering::AcqRel) {
                    tracing::error!(error = %e, "couldn't save the new Kick sign-in; it's kept for this session, saving is retried");
                }
            }
        }
    }

    fn save_again(&self, t: &KickTokens) {
        if self.unsaved.load(Ordering::Acquire) {
            let mut last = self.last_save_try.lock().unwrap_or_else(|p| p.into_inner());
            if last.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(30)) {
                *last = Some(std::time::Instant::now());
                self.save(t);
            }
        }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, KickError> {
        let mut token = self.access().await?;
        for attempt in 0..2 {
            let mut req =
                self.http.request(method.clone(), format!("{}{path}", self.base)).query(query).bearer_auth(&token);
            if let Some(b) = &body {
                req = req.json(b);
            }
            let res = req.send().await.map_err(KickError::network)?;
            if res.status().as_u16() == 401 && attempt == 0 {
                token = self.refresh_after_401(&token).await?;
                continue;
            }
            if !res.status().is_success() {
                return Err(KickError::from_response(res).await);
            }
            if res.status().as_u16() == 204 {
                return Ok(Value::Null);
            }
            return Ok(res.json().await.unwrap_or(Value::Null));
        }
        Err(KickError::SignInNeeded)
    }

    /// The token's owner (Kick returns the caller when no id is given).
    pub async fn me(&self) -> Result<KickUser, KickError> {
        let v = self.call(Method::GET, "/public/v1/users", &[], None).await?;
        let u = v.pointer("/data/0").ok_or_else(|| KickError::Refused("no user returned".into()))?;
        let id = match u.get("user_id") {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => return Err(KickError::Refused("the user has no id".into())),
        };
        Ok(KickUser {
            id,
            name: u.get("name").and_then(Value::as_str).unwrap_or("Kick").to_string(),
            avatar_url: u.get("profile_picture").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
        })
    }

    pub async fn send_chat(&self, broadcaster: &str, content: &str, reply_to: Option<&str>) -> Result<(), KickError> {
        let mut body = json!({ "type": "user", "content": content, "broadcaster_user_id": numeric(broadcaster)? });
        if let Some(r) = reply_to {
            body["reply_to_message_id"] = json!(r);
        }
        self.call(Method::POST, "/public/v1/chat", &[], Some(body)).await.map(|_| ())
    }

    pub async fn delete_message(&self, message_id: &str) -> Result<(), KickError> {
        let id: String = message_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        if id.is_empty() {
            return Err(KickError::Refused("that isn't a message id".into()));
        }
        self.call(Method::DELETE, &format!("/public/v1/chat/{id}"), &[], None).await.map(|_| ())
    }

    /// `seconds = None` bans; otherwise a timeout, rounded up to Kick's whole minutes.
    pub async fn ban(
        &self,
        broadcaster: &str,
        user: &str,
        seconds: Option<u32>,
        reason: Option<&str>,
    ) -> Result<(), KickError> {
        let mut body = json!({ "broadcaster_user_id": numeric(broadcaster)?, "user_id": numeric(user)? });
        if let Some(s) = seconds {
            body["duration"] = json!(s.div_ceil(60).clamp(1, 10_080));
        }
        if let Some(r) = reason.filter(|r| !r.is_empty()) {
            body["reason"] = json!(r.chars().take(100).collect::<String>());
        }
        self.call(Method::POST, "/public/v1/moderation/bans", &[], Some(body)).await.map(|_| ())
    }

    pub async fn unban(&self, broadcaster: &str, user: &str) -> Result<(), KickError> {
        let body = json!({ "broadcaster_user_id": numeric(broadcaster)?, "user_id": numeric(user)? });
        self.call(Method::DELETE, "/public/v1/moderation/bans", &[], Some(body)).await.map(|_| ())
    }

    /// Subscribes the channel's events to the app's webhook (delivered to the relay).
    pub async fn subscribe_events(&self, broadcaster: &str) -> Result<(), KickError> {
        let events: Vec<Value> = EVENTS.iter().map(|(n, v)| json!({ "name": n, "version": v })).collect();
        let body = json!({ "broadcaster_user_id": numeric(broadcaster)?, "events": events, "method": "webhook" });
        self.call(Method::POST, "/public/v1/events/subscriptions", &[], Some(body)).await.map(|_| ())
    }
}

impl KickApi {
    /// Categories matching `query` (`GET /public/v1/categories?q=`), up to 10.
    pub async fn search_categories(&self, query: &str) -> Result<Vec<ferrocast_connector::CategoryHit>, KickError> {
        let q: String = query.trim().chars().take(100).collect();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let v = self.call(Method::GET, "/public/v1/categories", &[("q", q.as_str())], None).await?;
        Ok(v.get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let id = match c.get("id")? {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => return None,
                };
                Some(ferrocast_connector::CategoryHit {
                    id,
                    name: c.get("name")?.as_str()?.to_string(),
                    image_url: c.get("thumbnail").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from),
                })
            })
            .take(10)
            .collect())
    }

    /// `PATCH /public/v1/channels`: title, category and tags (`channel:write`). Kick has
    /// no stream language. Returns the fields sent.
    pub async fn update_channel(
        &self,
        info: &ferrocast_core::stream_info::StreamInfo,
    ) -> Result<Vec<String>, KickError> {
        let mut body = json!({});
        let mut applied = Vec::new();
        if let Some(t) = &info.title {
            body["stream_title"] = json!(t);
            applied.push("title".to_string());
        }
        if let Some(c) = &info.category {
            let id = match c.ids.kick.clone() {
                Some(id) => id,
                None => self
                    .search_categories(&c.name)
                    .await?
                    .into_iter()
                    .find(|h| h.name.eq_ignore_ascii_case(c.name.trim()))
                    .map(|h| h.id)
                    .ok_or_else(|| KickError::Refused(format!("Kick has no category called \"{}\"", c.name)))?,
            };
            body["category_id"] = json!(numeric(&id)?);
            applied.push("category".to_string());
        }
        if let Some(tags) = &info.tags {
            body["custom_tags"] = json!(tags);
            applied.push("tags".to_string());
        }
        if applied.is_empty() {
            return Ok(applied);
        }
        match self.call(Method::PATCH, "/public/v1/channels", &[], Some(body)).await {
            Err(KickError::Forbidden(_)) => Err(KickError::MissingScope("channel:write".into())),
            other => other.map(|_| applied),
        }
    }
}

/// Unverified against a live Kick API call: Kick Public API v1 `/public/v1/channels` is
/// documented to expose `data[0].stream.{is_live, viewer_count}` and `/public/v1/livestreams`
/// to expose `data[0].viewer_count`; confirm against an active Kick broadcast in QA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KickChannelViewers {
    Offline,
    Live(u64),
    LiveMissingCount,
}

fn parse_u64_lenient(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// Parses `GET /public/v1/channels` for live status and `stream.viewer_count`.
pub fn parse_channel_viewers(v: &Value) -> KickChannelViewers {
    let Some(stream) = v.pointer("/data/0/stream") else {
        return KickChannelViewers::Offline;
    };
    if stream.get("is_live").and_then(Value::as_bool) != Some(true) {
        return KickChannelViewers::Offline;
    }
    match parse_u64_lenient(stream.get("viewer_count")) {
        Some(count) => KickChannelViewers::Live(count),
        None => KickChannelViewers::LiveMissingCount,
    }
}

/// Parses `data[0].active_subscribers_count` from `GET /public/v1/channels`.
pub fn parse_active_subscribers(v: &Value) -> Option<u64> {
    parse_u64_lenient(v.pointer("/data/0/active_subscribers_count"))
}

/// Parses `GET /public/v1/livestreams` for `viewer_count`.
pub fn parse_livestream_viewers(v: &Value, broadcaster_id: Option<&str>) -> Option<u64> {
    let items = v.get("data").and_then(Value::as_array)?;
    let entry = if let Some(bid) = broadcaster_id {
        items.iter().find(|item| match item.get("broadcaster_user_id") {
            Some(Value::Number(n)) => n.to_string() == bid,
            Some(Value::String(s)) => s == bid,
            _ => false,
        })
    } else {
        items.first()
    }?;
    parse_u64_lenient(entry.get("viewer_count"))
}

impl KickApi {
    /// Go live everywhere: `GET /public/v1/channels` for the signed-in channel's stream URL and
    /// key. Kick leaves the key out without `streamkey:read`, so an older sign-in is told to
    /// reconnect.
    pub async fn ingest(&self) -> Result<ferrocast_connector::Ingest, KickError> {
        let v = match self.call(Method::GET, "/public/v1/channels", &[], None).await {
            Err(KickError::Forbidden(_)) => return Err(KickError::MissingScope("streamkey:read".into())),
            other => other?,
        };
        let stream = v.pointer("/data/0/stream");
        let field = |name: &str| {
            stream
                .and_then(|s| s.get(name))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        let key = field("key").ok_or_else(|| KickError::MissingScope("streamkey:read".into()))?;
        let url = field("url")
            .filter(|u| u.starts_with("rtmps://") || u.starts_with("rtmp://"))
            .ok_or_else(|| KickError::Refused("Kick didn't give out the stream address".into()))?;
        Ok(ferrocast_connector::Ingest { url: with_app(&url), key, backup: None, note: None })
    }

    /// The channel's active paid subscribers (`active_subscribers_count` of `GET /public/v1/channels`).
    /// Kick's public API has no follower total (its `GetChannel` schema lists only subscriber
    /// counts), so followers are counted by the engine from the follows it sees.
    /// `None` when Kick's answer has no such field (the engine then says "not available").
    pub async fn subscriber_total(&self) -> Result<Option<u64>, KickError> {
        let v = match self.call(Method::GET, "/public/v1/channels", &[], None).await {
            Err(KickError::Forbidden(_)) => return Err(KickError::MissingScope("channel:read".into())),
            other => other?,
        };
        Ok(parse_active_subscribers(&v))
    }

    /// Concurrent viewer count for the signed-in Kick channel when live.
    /// Reads `/public/v1/channels` first and falls back to `/public/v1/livestreams` if
    /// `is_live` is true without a `viewer_count` field on the channel stream object.
    pub async fn stream_viewers(&self, broadcaster_id: &str) -> Result<Option<u64>, KickError> {
        let v = match self.call(Method::GET, "/public/v1/channels", &[], None).await {
            Err(KickError::Forbidden(_)) => return Err(KickError::MissingScope("channel:read".into())),
            other => other?,
        };
        match parse_channel_viewers(&v) {
            KickChannelViewers::Offline => Ok(None),
            KickChannelViewers::Live(count) => Ok(Some(count)),
            KickChannelViewers::LiveMissingCount => {
                let id = numeric(broadcaster_id)?.to_string();
                let lv = match self
                    .call(Method::GET, "/public/v1/livestreams", &[("broadcaster_user_id", id.as_str())], None)
                    .await
                {
                    Err(KickError::Forbidden(_)) => return Err(KickError::MissingScope("channel:read".into())),
                    other => other?,
                };
                Ok(parse_livestream_viewers(&lv, Some(id.as_str())))
            }
        }
    }
}

/// Kick streams through Amazon IVS, whose RTMP application is `app`; Kick's API gives the
/// server without it (`rtmps://….global-contribute.live-video.net`), as its dashboard shows.
pub(crate) fn with_app(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    if after_scheme.contains('/') { url.to_string() } else { format!("{url}/app") }
}

fn numeric(id: &str) -> Result<u64, KickError> {
    id.parse().map_err(|_| KickError::Refused(format!("\"{id}\" isn't a Kick user id")))
}
