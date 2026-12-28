//! What the dashboard can ask the engine to do: tests, chat, moderation, panic mode, and
//! saving rules, goals, commands and settings. Each save validates, persists, then updates
//! the in-memory state the pipeline reads.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use ferrocast_connector::{Connector, ConnectorError, max_chat_chars, split_chat};
use ferrocast_core::alert::AlertRule;
use ferrocast_core::command::{Command, Timer};
use ferrocast_core::event::{Event, Millis, Origin, Platform};
use ferrocast_core::filter::FilterConfig;
use ferrocast_core::goal::Goal;
use ferrocast_core::moderation::{BanEntry, PanicConfig, plan_panic};
use ferrocast_core::sample;
use ferrocast_core::tts::TtsPolicy;
use ferrocast_store::repo;
use serde::Serialize;
use serde_json::json;

use crate::frames::{LiveFrame, Notice, NoticeLevel};
use crate::state::Why;
use crate::{Engine, EngineError, now};

type ActionFuture<'a> = Pin<Box<dyn Future<Output = Result<(), ConnectorError>> + Send + 'a>>;

/// Result of an action across platforms.
#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct Outcome {
    pub ok: Vec<Platform>,
    pub failed: Vec<Failure>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Failure {
    pub platform: Platform,
    pub reason: String,
}

impl Engine {
    /// Runs a platform action in the background and reports failures as a notice. Used by
    /// the pipeline, which must never wait on the network.
    pub(crate) fn spawn_action<F>(&self, platform: Platform, what: &'static str, f: F)
    where
        F: for<'a> FnOnce(&'a Arc<dyn Connector>) -> ActionFuture<'a> + Send + 'static,
    {
        let Some(c) = self.connector(platform) else {
            return;
        };
        let engine = self.clone();
        tokio::spawn(async move {
            if let Err(err) = f(&c).await {
                tracing::warn!(%err, what, "platform action failed");
                engine.send_live(LiveFrame::new(
                    "notice",
                    &Notice::new(NoticeLevel::Warn, format!("{platform}: couldn't {what}")).detail(err.to_string()),
                ));
            }
        });
    }

    /// Fires a test event of `kind` through the real pipeline (API `POST /test`).
    pub async fn test(&self, kind: &str, platform: Option<Platform>) -> Result<(), EngineError> {
        self.test_with(kind, platform, TestOptions::default()).await
    }

    /// A test event with a chosen amount and, for the designer's "Send test alert", the
    /// design to show it with (instead of the one in use).
    pub async fn test_with(
        &self,
        kind: &str,
        platform: Option<Platform>,
        opts: TestOptions,
    ) -> Result<(), EngineError> {
        let at = now();
        let mut event = match platform {
            Some(p) => sample::sample(kind, p, at),
            None => sample::any_sample(kind, at),
        }
        .ok_or_else(|| EngineError::Invalid(format!("There's no test for \"{kind}\" on that platform.")))?;
        if let Some(amount) = opts.amount {
            set_amount(&mut event, amount)?;
        }
        if let Some(id) = opts.design_id.as_deref() {
            self.check_design_not_pulled(id).await?;
            let d = self.design(id).await?;
            if d.kind() != ferrocast_core::design::DesignKind::Alert {
                return Err(EngineError::Invalid("design_id: test alerts need an alert design.".into()));
            }
            // The pipeline gives the event its id; the design is found by this unique key.
            let key = format!("design-test-{}", ferrocast_store::new_id());
            event.source_id = Some(key.clone());
            self.put_test_design(&key, d);
        }
        self.submit(event).await
    }

    /// A sample for an overlay in test mode (API-REQUESTS R12): an event and, when a rule
    /// covers it, the alert it would show. Nothing touches the real queue, log or goals.
    pub fn preview(&self, n: u64) -> (Event, Option<ferrocast_core::alert::RenderedAlert>) {
        const KINDS: [&str; 6] = ["follow", "tip", "chat", "subscription", "raid", "platform_gift"];
        let at = now();
        let kind = KINDS[(n as usize) % KINDS.len()];
        let chat = || {
            let mut actor = ferrocast_core::event::Actor::named(Platform::Twitch, "PreviewViewer");
            actor.id = Some("preview".into());
            Event::live(
                Platform::Twitch,
                None,
                at,
                ferrocast_core::event::EventKind::ChatMessage {
                    actor,
                    content: ferrocast_core::event::Content::plain("This is how chat looks on stream."),
                    reply_to: None,
                    is_action: false,
                },
            )
        };
        let mut e = if kind == "chat" { chat() } else { sample::any_sample(kind, at).unwrap_or_else(chat) };
        e.id = format!("preview-{n}");
        e.origin = Origin::Test;
        e.seq = self.next_seq();
        e.received_at = at;
        let (rules, design) = {
            let st = self.state();
            (st.rules.clone(), st.active_design.clone())
        };
        let pulled = self.pulled_items();
        let alert =
            e.may_alert().then(|| crate::pipeline::select_unpulled(&rules, &e, &pulled)).flatten().map(|(rule, v)| {
                let mut a = ferrocast_core::alert::render(&format!("preview-{n}"), &rule, &v, &e);
                if let Some(d) = &design
                    && let Some((key, dv)) = ferrocast_core::design::pick(d, &e)
                {
                    ferrocast_core::design::render_onto(&mut a, d, key, dv, &e);
                }
                a
            });
        (e, alert)
    }

    /// Replays a logged event as a new alert.
    pub async fn replay(&self, event_id: &str) -> Result<(), EngineError> {
        let id = event_id.to_string();
        let mut e = self.db(move |s| repo::events::get(s, &id)).await?.ok_or(EngineError::NotFound("event"))?;
        // Only alerts can be replayed: replaying "stream started" or a ban would re-run
        // their side effects.
        if !e.kind.is_alertable() {
            return Err(EngineError::Invalid("Only events that showed an alert can be replayed.".into()));
        }
        e.origin = Origin::Replay;
        if let ferrocast_core::event::EventKind::Tip { provider, payment_ref, .. } = &e.kind {
            let p = crate::tip_pro::tip_provider_key(*provider).to_string();
            let pid = payment_ref.clone();
            if let Ok(Some(req)) = self.db(move |s| repo::requests::get(s, &p, &pid)).await
                && !req.title.is_empty()
            {
                e.item_title = Some(req.title);
            }
        }
        // A replay is a new event; keeping the platform id would make it a duplicate.
        e.source_id = None;
        e.occurred_at = Millis(0);
        self.submit(e).await
    }

    pub fn why(&self, event_id: &str) -> Option<Why> {
        self.state().why(event_id).cloned()
    }

    /// Sends a chat message to some or all connected platforms.
    pub async fn send_chat(
        &self,
        text: &str,
        platforms: &[Platform],
        reply_to: Option<(Platform, String)>,
    ) -> Result<Outcome, EngineError> {
        let text = ferrocast_core::command::safe_reply(text);
        if text.is_empty() {
            return Err(EngineError::Invalid("The message is empty.".into()));
        }
        let targets: Vec<Platform> = if platforms.is_empty() { Platform::CHAT.to_vec() } else { platforms.to_vec() };
        let mut out = Outcome::default();
        for p in targets {
            let Some(c) = self.connector(p) else {
                out.failed.push(Failure { platform: p, reason: format!("{p} isn't connected") });
                continue;
            };
            let reply = reply_to.as_ref().filter(|(rp, _)| *rp == p).map(|(_, id)| id.as_str());
            let mut result = Ok(());
            for chunk in split_chat(&text, max_chat_chars(p)) {
                result = c.send_chat(&chunk, reply).await;
                if result.is_err() {
                    break;
                }
            }
            match result {
                Ok(()) => out.ok.push(p),
                Err(e) => out.failed.push(Failure { platform: p, reason: e.to_string() }),
            }
        }
        Ok(out)
    }

    pub async fn delete_message(&self, platform: Platform, message_id: &str) -> Result<(), EngineError> {
        let c = self.connector(platform).ok_or(ConnectorError::NotConnected(platform))?;
        // Facebook's delete is by object id, and the Page's token can delete a post or a live
        // video too: only a comment that came in on the live video here is deleted.
        if platform == Platform::Facebook {
            let id = message_id.to_string();
            let known = self.db(move |s| ferrocast_store::repo::events::by_source(s, Platform::Facebook, &id)).await?;
            if known.is_none() {
                return Err(EngineError::Missing {
                    code: "facebook_comment_unknown",
                    message: "Ferrocast hasn't seen that comment on your Page.",
                    hint: "Only comments that came in on your live video can be deleted here.",
                });
            }
        }
        c.delete_message(message_id).await?;
        self.hide_message(platform, message_id);
        Ok(())
    }

    pub async fn timeout(
        &self,
        platform: Platform,
        user_id: &str,
        seconds: u32,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        if !(1..=1_209_600).contains(&seconds) {
            return Err(EngineError::Invalid("Timeouts are 1 second to 14 days.".into()));
        }
        let c = self.connector(platform).ok_or(ConnectorError::NotConnected(platform))?;
        c.timeout(user_id, seconds, reason).await?;
        self.clear_highlight_if_user_id(platform, user_id);
        self.purge_chat_tts_user(platform, user_id);
        self.cleanup_pending_tts_for_user(platform, user_id).await;
        self.count_timeout(platform, user_id).await;
        Ok(())
    }

    /// Adds one to the viewer card's timeout count.
    pub(crate) async fn count_timeout(&self, platform: Platform, user_id: &str) {
        let uid = user_id.to_string();
        if let Err(err) = self.db(move |s| repo::viewers::add_timeout(s, platform, &uid)).await {
            tracing::warn!(%err, "couldn't count a timeout");
        }
    }

    /// Messages the filter is holding for a mod, oldest first.
    pub async fn held(&self) -> Result<Vec<Event>, EngineError> {
        self.db(|s| repo::events::held(s, 200)).await
    }

    /// Lets a held message through: it shows in chat overlays as if it had passed (R-48).
    pub async fn release_held(&self, event_id: &str) -> Result<(), EngineError> {
        let id = event_id.to_string();
        let e = self.db(move |s| repo::events::take_held(s, &id, true)).await?.ok_or(HELD_GONE)?;
        if let Some(sid) = &e.source_id {
            self.forget_hidden(e.platform, sid);
        }
        let mut public = e.clone();
        public.raw = None;
        self.send_overlay(crate::frames::OverlayFrame::new(crate::frames::Audience::Chat, e.seq, "event", &public));
        self.held_resolved(&e, "released");
        Ok(())
    }

    /// Tells every dashboard a held message was dealt with, so another mod's list clears
    /// too. It gets its own (newer) seq, so a dashboard that reconnects with a `since` from
    /// after the `held` mark still replays it.
    fn held_resolved(&self, e: &Event, outcome: &str) {
        self.send_live_event(
            self.next_seq(),
            crate::frames::LiveFrame::new(
                "held_resolved",
                &serde_json::json!({ "event_id": e.id, "outcome": outcome }),
            ),
        );
    }

    /// Throws a held message away and deletes it on its platform.
    pub async fn drop_held(&self, event_id: &str) -> Result<(), EngineError> {
        let id = event_id.to_string();
        let e = self.db(move |s| repo::events::take_held(s, &id, false)).await?.ok_or(HELD_GONE)?;
        if let Some(mid) = e.source_id.clone().filter(|m| !m.is_empty()) {
            self.spawn_action(e.platform, "delete a held message", move |c| {
                Box::pin(async move { c.delete_message(&mid).await })
            });
        }
        self.held_resolved(&e, "dropped");
        Ok(())
    }

    /// Bans on the source platform, adds to the shared list, and with `everywhere` bans
    /// the linked accounts on other connected platforms too.
    pub async fn ban(
        &self,
        platform: Platform,
        user_id: &str,
        login: &str,
        display_name: Option<&str>,
        reason: Option<String>,
        everywhere: bool,
    ) -> Result<Outcome, EngineError> {
        let mut out = Outcome::default();
        let mut entry = BanEntry {
            platform,
            user_id: Some(user_id.to_string()),
            login: login.to_string(),
            reason: reason.clone(),
            at: now(),
            linked: Vec::new(),
            display_name: display_name.unwrap_or(login).to_string(),
            everywhere,
            by: None,
            offline: false,
        };
        if everywhere {
            let (p, uid) = (platform, user_id.to_string());
            if let Ok(card) = self.db(move |s| repo::viewers::card(s, p, &uid)).await {
                for id in card.identities {
                    let ip: Platform = serde_json::from_value(json!(id.platform)).unwrap_or(platform);
                    if ip != platform {
                        entry.linked.push((ip, id.user_id));
                    }
                }
            }
        }
        let mut targets = vec![(platform, user_id.to_string())];
        targets.extend(entry.linked.iter().cloned());
        // Platforms that don't let apps ban (Facebook): nothing was banned there.
        let mut unsupported = 0usize;
        for (p, uid) in targets {
            match self.connector(p) {
                Some(c) => match c.ban(&uid, reason.as_deref()).await {
                    Ok(()) => {
                        self.clear_highlight_if_user_id(p, &uid);
                        self.purge_chat_tts_user(p, &uid);
                        self.cleanup_pending_tts_for_user(p, &uid).await;
                        out.ok.push(p);
                    }
                    Err(e) => {
                        if matches!(e, ConnectorError::NotSupported { .. }) {
                            unsupported += 1;
                        }
                        out.failed.push(Failure { platform: p, reason: e.to_string() });
                    }
                },
                None => out.failed.push(Failure { platform: p, reason: format!("{p} isn't connected") }),
            }
        }
        // Nothing was banned anywhere because every platform said it can't: don't write down a
        // ban that did not happen (the person would show as banned and still be commenting).
        if out.ok.is_empty() && unsupported > 0 && unsupported == out.failed.len() {
            return Ok(out);
        }
        let _one_at_a_time = self.config_lock().await;
        let mut list = self.state().bans.clone();
        list.add(entry);
        let saved = list.clone();
        self.db(move |s| repo::bot::save_ban_list(s, &saved)).await?;
        self.state_mut().bans = list;
        Ok(out)
    }

    /// A `cloud_moderation` item from the link (API.md §9.5 Offline): a phone banned or timed
    /// out someone through the cloud bot while this PC was off. The platform already took it,
    /// so it's only recorded here, as if done on this PC: a ban joins the shared list (marked
    /// `offline`, by the mod's name; Unban works as usual), a timeout counts on the viewer's
    /// card. The link resends an item until it's acked, and a ban already on the list isn't
    /// added twice.
    pub(crate) async fn apply_cloud_moderation(&self, payload: &serde_json::Value) {
        let platform = match payload["platform"].as_str() {
            Some("twitch") => Platform::Twitch,
            Some("kick") => Platform::Kick,
            Some("youtube") => Platform::Youtube,
            _ => return,
        };
        let Some(user_id) = payload["target_id"].as_str().filter(|s| !s.is_empty()) else { return };
        let text = |k: &str| {
            payload[k].as_str().filter(|s| !s.trim().is_empty()).map(|s| s.chars().take(500).collect::<String>())
        };
        match payload["action"].as_str() {
            Some("ban") => {
                let login = text("target_login").unwrap_or_else(|| user_id.to_string());
                let entry = BanEntry {
                    platform,
                    user_id: Some(user_id.to_string()),
                    display_name: text("target_name").unwrap_or_else(|| login.clone()),
                    login,
                    reason: text("reason"),
                    at: payload["at"].as_i64().filter(|a| *a > 0).map_or_else(now, Millis),
                    linked: Vec::new(),
                    everywhere: false,
                    // A mod's phone names the mod; the streamer's own phone is the streamer.
                    by: if payload["by_role"] == "mod" { text("by_device") } else { None },
                    offline: true,
                };
                let _one_at_a_time = self.config_lock().await;
                let mut list = self.state().bans.clone();
                list.add(entry);
                let saved = list.clone();
                if let Err(err) = self.db(move |s| repo::bot::save_ban_list(s, &saved)).await {
                    tracing::warn!(%err, "couldn't record a ban made from a phone");
                    return;
                }
                self.state_mut().bans = list;
            }
            Some("timeout") => self.count_timeout(platform, user_id).await,
            other => tracing::debug!(action = ?other, "ignored a cloud moderation item"),
        }
    }

    pub async fn unban(&self, platform: Platform, user_id: &str) -> Result<(), EngineError> {
        {
            let _one_at_a_time = self.config_lock().await;
            let mut list = self.state().bans.clone();
            list.remove(platform, user_id);
            let saved = list.clone();
            self.db(move |s| repo::bot::save_ban_list(s, &saved)).await?;
            self.state_mut().bans = list;
        }
        if let Some(c) = self.connector(platform) {
            c.unban(user_id).await?;
        }
        Ok(())
    }

    pub fn bans(&self) -> ferrocast_core::moderation::BanList {
        self.state().bans.clone()
    }

    /// Turns panic mode on or off on every connected platform (R-50). Returns what was
    /// actually switched on each platform.
    pub async fn panic(&self, on: bool) -> Result<PanicResult, EngineError> {
        let (cfg, connected) = {
            let st = self.state();
            let connected: Vec<_> = self.connectors().iter().map(|c| (c.platform(), c.capabilities())).collect();
            (st.panic.clone(), connected)
        };
        let plan = plan_panic(&cfg, &connected, on);
        let mut applied = Vec::new();
        let mut failed = Vec::new();
        for pp in &plan.platforms {
            let mut modes = Vec::new();
            if let Some(c) = self.connector(pp.platform) {
                for change in &pp.changes {
                    match c.set_mode(*change).await {
                        Ok(()) => modes.push(mode_name(change.mode).to_string()),
                        Err(err) => failed.push(format!("{} on {}: {err}", mode_label(change.mode), pp.platform)),
                    }
                }
            }
            applied.push(AppliedModes { platform: pp.platform, modes });
        }
        {
            let _tts_op = self.inner.tts_op.lock().await;
            {
                let mut st = self.state_mut();
                st.panic_on = on;
                st.tts_paused = plan.pause_tts;
            }
            if plan.pause_tts {
                self.stop_chat_tts();
            } else {
                self.wake_chat_tts();
            }
        }
        if on && plan.pause_alerts {
            self.queue_pause().await;
        } else if !on && cfg.pause_alerts {
            self.queue_resume().await;
        }
        // Every open dashboard shows the same switches and one clear line (R-22).
        self.send_live(LiveFrame::new("panic", &json!({ "on": on, "plan": cfg })));
        let (message, what) = if on {
            ("Panic mode is on", "Chat is locked down and alerts are paused.")
        } else {
            ("Panic mode is off", "Chat and alerts are back to normal.")
        };
        let notice = if failed.is_empty() {
            Notice::new(if on { NoticeLevel::Warn } else { NoticeLevel::Info }, message).detail(what)
        } else {
            Notice::new(NoticeLevel::Error, format!("{message}, some changes failed"))
                .detail(format!("{what} Some changes didn't apply: {}.", failed.join("; ")))
        };
        self.send_live(LiveFrame::new("notice", &notice.key("panic")));
        Ok(PanicResult { on, applied })
    }

    pub fn panic_state(&self) -> (bool, PanicConfig) {
        let st = self.state();
        (st.panic_on, st.panic.clone())
    }

    pub async fn save_panic(&self, cfg: PanicConfig) -> Result<PanicConfig, EngineError> {
        cfg.validate().map_err(EngineError::Invalid)?;
        let _one_at_a_time = self.config_lock().await;
        let saved = cfg.clone();
        self.db(move |s| repo::settings::set(s, "panic", &saved)).await?;
        self.state_mut().panic = cfg.clone();
        Ok(cfg)
    }

    pub fn filter(&self) -> FilterConfig {
        self.state().filter.clone()
    }

    pub async fn save_filter(&self, cfg: FilterConfig) -> Result<FilterConfig, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        cfg.validate().map_err(EngineError::Invalid)?;
        let saved = cfg.clone();
        self.db(move |s| repo::settings::set(s, "filter", &saved)).await?;
        self.state_mut().filter = cfg.clone();
        Ok(cfg)
    }

    pub fn tts_policy(&self) -> TtsPolicy {
        self.state().tts.clone()
    }

    pub async fn save_tts(&self, mut p: TtsPolicy) -> Result<TtsPolicy, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        if p.max_chars == 0 || p.max_chars > 500 {
            return Err(EngineError::Invalid("TTS can read 1 to 500 characters.".into()));
        }
        p.chat.command = p.chat.command.trim().to_string();
        if let Err(err) = p.chat.validate() {
            return Err(EngineError::Invalid(err));
        }
        let saved = p.clone();
        self.db(move |s| repo::settings::set(s, "tts", &saved)).await?;
        {
            let _tts_op = self.inner.tts_op.lock().await;
            self.state_mut().tts = p.clone();
            if !p.enabled || !p.chat.enabled {
                self.stop_chat_tts();
            } else {
                self.wake_chat_tts();
            }
        }
        Ok(p)
    }

    pub(crate) async fn cleanup_pending_tts_for_user(&self, platform: Platform, user_id: &str) {
        if user_id.is_empty() {
            return;
        }
        let key = (platform, user_id.to_string());
        let uid = user_id.to_string();
        match self.db(move |s| repo::events::drop_pending_tts_for_user(s, platform, &uid)).await {
            Ok(n) => {
                self.inner.blocked_pending_tts_users.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
                if n > 0 {
                    self.push_tts_pending().await;
                }
            }
            Err(err) => {
                tracing::warn!(%platform, user_id, error = %err, "couldn't drop pending chat TTS items for moderated user");
                self.inner.blocked_pending_tts_users.lock().unwrap_or_else(|p| p.into_inner()).insert(key);
                self.send_live(LiveFrame::new(
                    "notice",
                    &Notice::new(NoticeLevel::Warn, "Couldn't clear held chat TTS for moderated user").detail(
                        "Pending approval items for that user are blocked and cleanup will retry automatically.",
                    ),
                ));
                let eng = self.clone();
                let uid_retry = user_id.to_string();
                tokio::spawn(async move {
                    for _ in 0..3 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        let uid = uid_retry.clone();
                        match eng.db(move |s| repo::events::drop_pending_tts_for_user(s, platform, &uid)).await {
                            Ok(n) => {
                                eng.inner
                                    .blocked_pending_tts_users
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .remove(&(platform, uid_retry));
                                if n > 0 {
                                    eng.push_tts_pending().await;
                                }
                                break;
                            }
                            Err(_) => continue,
                        }
                    }
                });
            }
        }
    }

    /// Approves (reads aloud via the alert overlays) or rejects a held TTS message.
    pub async fn decide_tts(&self, id: &str, approve: bool) -> Result<(), EngineError> {
        let pid = id.to_string();
        if !approve {
            let _ = self
                .db(move |s| repo::events::take_pending_tts(s, &pid))
                .await?
                .ok_or(EngineError::NotFound("TTS message"))?;
            self.push_tts_pending().await;
            return Ok(());
        }
        let peek_id = pid.clone();
        let peeked = self
            .db(move |s| repo::events::get_pending_tts(s, &peek_id))
            .await?
            .ok_or(EngineError::NotFound("TTS message"))?;
        let eid = peeked.event_id.clone();
        let ev = self.db(move |s| repo::events::get(s, &eid)).await.ok().flatten();
        let chat_actor = ev.as_ref().and_then(|e| match &e.kind {
            ferrocast_core::event::EventKind::ChatMessage { actor, .. } => Some((e, actor)),
            _ => None,
        });
        if let Some((chat_ev, actor)) = chat_actor {
            if let Some(uid) = actor.id.as_deref().filter(|s| !s.is_empty()) {
                let blocked = self
                    .inner
                    .blocked_pending_tts_users
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&(chat_ev.platform, uid.to_string()));
                if blocked {
                    let uid_owned = uid.to_string();
                    let p = chat_ev.platform;
                    match self.db(move |s| repo::events::drop_pending_tts_for_user(s, p, &uid_owned)).await {
                        Ok(n) => {
                            self.inner
                                .blocked_pending_tts_users
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .remove(&(p, uid.to_string()));
                            if n > 0 {
                                self.push_tts_pending().await;
                            }
                            return Err(EngineError::NotFound("TTS message"));
                        }
                        Err(_) => {
                            return Err(EngineError::Conflict(
                                "Pending TTS cleanup is still retrying after moderation.".into(),
                            ));
                        }
                    }
                }
            }

            // Honor pause, mute, and chat-TTS enabled controls before consuming the held item.
            let (item, generation) = {
                let _tts_op = self.inner.tts_op.lock().await;
                let muted = self.inner.queue.lock().await.is_muted();
                let allowed = {
                    let st = self.state();
                    !st.tts_paused && st.tts.enabled && st.tts.chat.enabled
                };
                if muted || !allowed {
                    return Err(EngineError::Conflict("Chat TTS is paused, muted, or turned off.".into()));
                }
                let take_id = pid.clone();
                let consumed = self
                    .db(move |s| repo::events::take_pending_tts(s, &take_id))
                    .await?
                    .ok_or(EngineError::NotFound("TTS message"))?;
                let chat_item = crate::chat_tts::ChatTtsItem {
                    id: consumed.id,
                    event_id: consumed.event_id,
                    source_id: chat_ev.source_id.clone(),
                    platform: chat_ev.platform,
                    actor_id: actor.id.clone(),
                    text: consumed.text,
                };
                let generation = self.start_approved_chat_tts(&chat_item);
                (chat_item, generation)
            };
            self.push_tts_pending().await;
            let (media_id, duration_ms) = self.speak_local_to_media(&item.text).await;
            self.publish_chat_tts_after_synth(generation, &item, media_id, duration_ms).await;
            return Ok(());
        }

        let item = self
            .db(move |s| repo::events::take_pending_tts(s, &pid))
            .await?
            .ok_or(EngineError::NotFound("TTS message"))?;
        crate::studio::voice_commands::reading_aloud(&item.text, now().0);
        let audio = self.speak_to_media(&item.text).await;
        self.send_overlay(crate::frames::OverlayFrame::new(
            crate::frames::Audience::Alerts,
            self.next_seq(),
            "tts",
            &json!({ "id": item.id, "text": item.text, "audio": audio }),
        ));
        self.push_tts_pending().await;
        Ok(())
    }

    pub fn rules(&self) -> Vec<AlertRule> {
        self.state().rules.clone()
    }

    pub async fn save_rule(&self, mut rule: AlertRule) -> Result<AlertRule, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        rule.canonicalize().map_err(|e| EngineError::Invalid(e.to_string()))?;
        let saved = rule.clone();
        self.db(move |s| repo::rules::save(s, &saved)).await?;
        let rules = self.db(repo::rules::list).await?;
        self.state_mut().rules = rules;
        self.cloud_changed();
        Ok(rule)
    }

    pub async fn clone_rule_for_platform(
        &self,
        parent_id: &str,
        platform: Platform,
        rule: Option<AlertRule>,
    ) -> Result<repo::rules::ClonedPlatformRule, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let pid = parent_id.to_string();
        let res = self.db(move |s| repo::rules::clone_for_platform(s, &pid, platform, rule)).await?;
        // The rules come from the same transaction as the split, so a saved split always shows.
        self.state_mut().rules = res.rules.clone();
        for oid in &res.updated_overlay_ids {
            if let Ok(o) = self.overlay(oid).await {
                self.push_config(&o).await;
            }
        }
        if !res.updated_design_ids.is_empty() {
            // Designs were saved with the new rule ids (as `update_design` does after a save). The
            // overlays that follow them got the same ids in the same step, so they need no refresh.
            self.refresh_active_design().await;
        }
        self.cloud_changed();
        Ok(res)
    }

    pub async fn delete_rule(&self, id: &str) -> Result<(), EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let rid = id.to_string();
        self.db(move |s| repo::rules::delete(s, &rid)).await?;
        let rules = self.db(repo::rules::list).await?;
        self.state_mut().rules = rules;
        self.cloud_changed();
        Ok(())
    }

    pub fn goals(&self) -> Vec<Goal> {
        self.state().goals.clone()
    }

    pub async fn save_goal(&self, goal: Goal) -> Result<Goal, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let saved = goal.clone();
        self.db(move |s| repo::goals::save(s, &saved)).await?;
        let goals = self.db(repo::goals::list).await?;
        // The stored goal keeps its real progress, whatever `current` was sent.
        let stored = goals.iter().find(|g| g.id == goal.id).cloned().unwrap_or(goal);
        self.state_mut().goals = goals;
        self.broadcast_goals(self.next_seq());
        Ok(stored)
    }

    pub async fn delete_goal(&self, id: &str) -> Result<(), EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let gid = id.to_string();
        self.db(move |s| repo::goals::delete(s, &gid)).await?;
        let goals = self.db(repo::goals::list).await?;
        self.state_mut().goals = goals;
        self.broadcast_goals(self.next_seq());
        Ok(())
    }

    pub async fn adjust_goal(&self, id: &str, delta: i64) -> Result<Goal, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let gid = id.to_string();
        let g = self.db(move |s| repo::goals::adjust(s, &gid, delta)).await?;
        {
            let mut st = self.state_mut();
            if let Some(slot) = st.goals.iter_mut().find(|x| x.id == g.id) {
                *slot = g.clone();
            }
        }
        self.broadcast_goals(self.next_seq());
        Ok(g)
    }

    pub fn commands(&self) -> Vec<Command> {
        self.state().commands.clone()
    }

    pub async fn save_command(&self, cmd: Command) -> Result<Command, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let saved = cmd.clone();
        self.db(move |s| repo::bot::save_command(s, &saved)).await?;
        let all = self.db(repo::bot::commands).await?;
        self.state_mut().commands = all;
        Ok(cmd)
    }

    pub async fn delete_command(&self, id: &str) -> Result<(), EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let cid = id.to_string();
        self.db(move |s| repo::bot::delete_command(s, &cid)).await?;
        let all = self.db(repo::bot::commands).await?;
        self.state_mut().commands = all;
        Ok(())
    }

    pub fn timers(&self) -> Vec<Timer> {
        self.state().timers.clone()
    }

    pub async fn save_timer(&self, t: Timer) -> Result<Timer, EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let saved = t.clone();
        self.db(move |s| repo::bot::save_timer(s, &saved)).await?;
        let all = self.db(repo::bot::timers).await?;
        self.state_mut().timers = all;
        Ok(t)
    }

    pub async fn delete_timer(&self, id: &str) -> Result<(), EngineError> {
        let _one_at_a_time = self.config_lock().await;
        let tid = id.to_string();
        self.db(move |s| repo::bot::delete_timer(s, &tid)).await?;
        let all = self.db(repo::bot::timers).await?;
        self.state_mut().timers = all;
        Ok(())
    }

    /// This stream's numbers and the current viewer counts by platform.
    pub fn session_view(&self) -> (crate::state::Session, std::collections::HashMap<String, u64>) {
        let st = self.state();
        let viewers = st.viewers.iter().map(|(p, c)| (crate::platform_key(*p).to_string(), *c)).collect();
        (st.session.clone(), viewers)
    }

    /// Status for `GET /status`.
    pub fn status(&self) -> serde_json::Value {
        let st = self.state();
        json!({
            "live": { "twitch": st.live.get(&Platform::Twitch).copied().unwrap_or(false),
                      "youtube": st.live.get(&Platform::Youtube).copied().unwrap_or(false),
                      "kick": st.live.get(&Platform::Kick).copied().unwrap_or(false) },
            "connectors": st.connectors,
            "panic": st.panic_on,
            "session": st.session,
            "safe_mode": self.safe_mode_status(),
            "headless": self.is_headless(),
        })
    }

    /// Recent logged events as the dashboard sees them.
    pub async fn events(&self, before: Option<i64>, limit: u32, kinds: Vec<String>) -> Result<Vec<Event>, EngineError> {
        Ok(self
            .db(move |s| repo::events::recent(s, before, limit, &kinds))
            .await?
            .into_iter()
            .map(|(_, e)| e)
            .collect())
    }
}

const HELD_GONE: EngineError = EngineError::Missing {
    code: "held_not_found",
    message: "That message isn't waiting any more.",
    hint: "Another mod may have released or dropped it already.",
};

/// What panic mode switched on one platform.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AppliedModes {
    pub platform: Platform,
    pub modes: Vec<String>,
}

/// `POST /mod/panic`'s answer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PanicResult {
    pub on: bool,
    pub applied: Vec<AppliedModes>,
}

fn mode_name(m: ferrocast_core::event::ChatMode) -> &'static str {
    use ferrocast_core::event::ChatMode::*;
    match m {
        FollowersOnly => "followers_only",
        SubscribersOnly => "subscribers_only",
        EmoteOnly => "emote_only",
        Slow => "slow",
        UniqueChat => "unique_chat",
    }
}

fn mode_label(m: ferrocast_core::event::ChatMode) -> &'static str {
    use ferrocast_core::event::ChatMode::*;
    match m {
        FollowersOnly => "followers-only",
        SubscribersOnly => "subscribers-only",
        EmoteOnly => "emote-only",
        Slow => "slow mode",
        UniqueChat => "unique chat",
    }
}

/// Options for [`Engine::test_with`].
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct TestOptions {
    pub design_id: Option<String>,
    /// In major units: ₹750 is 750; also bits, gifted subs, raid viewers or sub months.
    pub amount: Option<f64>,
}

/// Puts `amount` into a sample event, so a test can check how big numbers look.
fn set_amount(e: &mut Event, amount: f64) -> Result<(), EngineError> {
    use ferrocast_core::event::EventKind;
    if !amount.is_finite() || amount <= 0.0 || amount > 1_000_000_000.0 {
        return Err(EngineError::Invalid("amount: must be a number above 0 and up to 1,000,000,000.".into()));
    }
    let whole = || u32::try_from(amount.round() as i64).unwrap_or(u32::MAX).max(1);
    match &mut e.kind {
        EventKind::Tip { money, .. } | EventKind::PaidMessage { money, .. } => {
            let digits = ferrocast_core::money::exponent(&money.currency);
            let minor = (amount * 10f64.powi(i32::try_from(digits).unwrap_or(2))).round() as i64;
            *money = ferrocast_core::money::Money::new(minor.max(1), &money.currency);
        }
        EventKind::PlatformGift { value, .. } => value.amount = u64::from(whole()),
        EventKind::GiftBatch { count, .. } => *count = whole(),
        EventKind::Raid { viewers, .. } => *viewers = whole(),
        EventKind::Subscription { months, .. } => *months = whole().min(1200),
        _ => return Err(EngineError::Invalid("amount: this kind of alert has no amount.".into())),
    }
    Ok(())
}
