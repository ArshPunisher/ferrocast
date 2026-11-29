//! Studio through the real engine: chat in, replies out (a fake platform records them), OBS
//! requests against the fake OBS from the testkit (never a real OBS), stream info against
//! fake platforms that accept or refuse.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ferrocast_connector::{CategoryHit, Connector, ConnectorError, StreamInfo};
use ferrocast_core::chatbot::{CounterDef, CounterOp};
use ferrocast_core::event::*;
use ferrocast_core::moderation::{Capabilities, ModeChange};
use ferrocast_core::moments::MomentKind;
use ferrocast_core::money::Money;
use ferrocast_obs::ObsConfig;
use ferrocast_testkit::obs::{FakeObs, closed_port, start as start_obs};
use serde_json::{Value, json};

use crate::{Engine, PasswordChange};

#[derive(Debug, Default)]
struct Fake {
    platform: Option<Platform>,
    said: Mutex<Vec<String>>,
    infos: Mutex<Vec<StreamInfo>>,
    refuse_scope: bool,
    /// YouTube with no broadcast yet (before the stream starts).
    no_broadcast: std::sync::atomic::AtomicBool,
    markers: Mutex<Vec<String>>,
    /// Thumbnails taken: (bytes, mime). Only a YouTube fake takes them.
    thumbs: Mutex<Vec<(usize, String)>>,
    /// What its category search finds, most watched first (none: "<q> result").
    categories: Vec<(&'static str, &'static str)>,
}

impl Fake {
    fn new(p: Platform) -> Arc<Fake> {
        Arc::new(Fake { platform: Some(p), ..Default::default() })
    }
    fn said(&self) -> Vec<String> {
        self.said.lock().unwrap().clone()
    }
}

#[async_trait]
impl Connector for Fake {
    fn platform(&self) -> Platform {
        self.platform.unwrap_or(Platform::Twitch)
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities { modes: vec![], can_ban: true, can_timeout: true, can_delete: true }
    }
    async fn send_chat(&self, text: &str, _reply_to: Option<&str>) -> ferrocast_connector::Result<()> {
        self.said.lock().unwrap().push(text.to_string());
        Ok(())
    }
    async fn delete_message(&self, _: &str) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn timeout(&self, _: &str, _: u32, _: Option<&str>) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn ban(&self, _: &str, _: Option<&str>) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn unban(&self, _: &str) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn set_mode(&self, _: ModeChange) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn update_stream_info(&self, info: &StreamInfo) -> ferrocast_connector::Result<Vec<String>> {
        if self.refuse_scope {
            return Err(ConnectorError::MissingScope { platform: self.platform(), scope: "channel:write".into() });
        }
        if self.no_broadcast.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(ConnectorError::Refused {
                platform: self.platform(),
                message: "you don't have a live or scheduled stream on YouTube".into(),
            });
        }
        self.infos.lock().unwrap().push(info.clone());
        Ok(info.fields().into_iter().map(String::from).collect())
    }
    async fn set_thumbnail(&self, image: &[u8], mime: &str) -> ferrocast_connector::Result<()> {
        if self.platform() != Platform::Youtube {
            return Err(ConnectorError::NotSupported { platform: self.platform(), what: "set a stream thumbnail" });
        }
        self.thumbs.lock().unwrap().push((image.len(), mime.to_string()));
        Ok(())
    }
    async fn search_categories(&self, q: &str) -> ferrocast_connector::Result<Vec<CategoryHit>> {
        if !self.categories.is_empty() {
            return Ok(self
                .categories
                .iter()
                .map(|(id, name)| CategoryHit { id: (*id).into(), name: (*name).into(), image_url: None })
                .collect());
        }
        Ok(vec![CategoryHit { id: "1".into(), name: format!("{q} result"), image_url: None }])
    }
    async fn create_marker(&self, d: &str) -> ferrocast_connector::Result<()> {
        self.markers.lock().unwrap().push(d.into());
        Ok(())
    }
    async fn followed_at(&self, user_id: &str) -> ferrocast_connector::Result<Option<i64>> {
        Ok((user_id == "fan-id").then(|| crate::now().0 - 400 * 86_400_000))
    }
}

async fn engine() -> (Engine, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let e =
        Engine::start_with_secrets(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default())).await.unwrap();
    (e, dir)
}

/// Points the engine at a fake OBS (tests never reach a real one).
async fn with_obs(e: &Engine) -> ferrocast_testkit::obs::St {
    let st = FakeObs::studio();
    let port = start_obs(st.clone()).await;
    e.save_obs(ObsConfig { host: "127.0.0.1".into(), port }, PasswordChange::Keep).await.unwrap();
    st
}

async fn without_obs(e: &Engine) {
    let port = closed_port().await;
    e.save_obs(ObsConfig { host: "127.0.0.1".into(), port }, PasswordChange::Keep).await.unwrap();
}

fn person(p: Platform, name: &str, roles: Roles) -> Actor {
    let mut a = Actor::named(p, name);
    a.id = Some(format!("{}-id", name.to_lowercase()));
    a.roles = roles;
    a
}

fn chat_as(a: &Actor, text: &str) -> Event {
    Event::live(
        a.platform,
        Some(format!("m-{}-{}", a.display_name, crate::now().0 ^ (text.len() as i64) ^ rand_id())),
        Millis(0),
        EventKind::ChatMessage { actor: a.clone(), content: Content::plain(text), reply_to: None, is_action: false },
    )
}

fn rand_id() -> i64 {
    i64::try_from(super::chatbot::random_u64() >> 2).unwrap_or(0)
}

async fn eventually(mut f: impl FnMut() -> bool) {
    for _ in 0..300 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never became true");
}

async fn said_eventually(fake: &Fake, needle: &str) {
    for _ in 0..300 {
        if fake.said().iter().any(|s| s.contains(needle)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never said {needle:?}; said {:?}", fake.said());
}

async fn go_live(e: &Engine) {
    e.ingest(Event::live(
        Platform::Twitch,
        Some(format!("online-{}", rand_id())),
        Millis(0),
        EventKind::StreamOnline { title: None },
    ))
    .await;
}

// ---------------------------------------------------------------- counters

#[tokio::test]
async fn counters_show_for_viewers_and_change_for_mods() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let c = e.create_counter(CounterDef::new("deaths"), 0).await.unwrap();
    assert_eq!((c.name.as_str(), c.value, c.command.as_deref()), ("deaths", 0, Some("!deaths")));
    let viewer = person(Platform::Twitch, "Viewer", Roles::empty());
    let m = person(Platform::Twitch, "Mod", Roles::MODERATOR);
    e.ingest(chat_as(&viewer, "!deaths +")).await;
    said_eventually(&tw, "Deaths: 0").await;
    assert_eq!(e.counter_view("deaths").unwrap().value, 0, "viewers can't change it");
    for (cmd, want) in
        [("!deaths +", 1), ("!DEATHS +5", 6), ("!deaths -", 5), ("!deaths set 10", 10), ("!deaths reset", 0)]
    {
        e.ingest(chat_as(&m, cmd)).await;
        let v = e.counter_view("deaths").unwrap().value;
        assert_eq!(v, want, "{cmd}");
    }
    e.ingest(chat_as(&m, "!deaths set lots")).await;
    said_eventually(&tw, "!deaths set 10").await;
    // The dashboard changes it too.
    assert_eq!(e.change_counter("deaths", CounterOp::Add(3)).await.unwrap().value, 3);
    assert!(matches!(
        e.change_counter("nope", CounterOp::Add(1)).await,
        Err(crate::EngineError::Missing { code: "counter_not_found", .. })
    ));
}

#[tokio::test]
async fn counters_clash_checks_and_template_variables() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    e.create_counter(CounterDef::new("deaths"), 4).await.unwrap();
    assert!(matches!(e.create_counter(CounterDef::new("deaths"), 0).await, Err(crate::EngineError::Conflict(_))));
    let mut clash = CounterDef::new("wins");
    clash.command = Some("!deaths".into());
    assert!(matches!(e.create_counter(clash, 0).await, Err(crate::EngineError::Conflict(_))));
    let mut builtin = CounterDef::new("wins");
    builtin.command = Some("!quote".into());
    assert!(matches!(e.create_counter(builtin, 0).await, Err(crate::EngineError::Conflict(_))));
    let bad = CounterDef { name: "Bad Name".into(), ..CounterDef::new("x") };
    assert!(matches!(e.create_counter(bad, 0).await, Err(crate::EngineError::Invalid(_))));
    // A custom command can read any counter.
    let cmd = ferrocast_core::command::Command {
        id: String::new(),
        name: "!rip".into(),
        aliases: vec![],
        response: "We died {count:deaths} times".into(),
        access: ferrocast_core::command::Access::Everyone,
        cooldown_s: 0,
        user_cooldown_s: 0,
        platforms: vec![],
        enabled: true,
    };
    e.save_command(cmd).await.unwrap();
    e.ingest(chat_as(&person(Platform::Twitch, "V", Roles::empty()), "!rip")).await;
    said_eventually(&tw, "We died 4 times").await;
    // A counter can't take a custom command's name.
    let mut taken = CounterDef::new("rips");
    taken.command = Some("!rip".into());
    assert!(matches!(e.create_counter(taken, 0).await, Err(crate::EngineError::Conflict(_))));
    // Patch: command off, then delete.
    let patch = json!({ "command": null, "reply": "{counter} = {count}" });
    let v = e.update_counter("deaths", patch.as_object().unwrap()).await.unwrap();
    assert!(v.command.is_none());
    assert!(e.update_counter("deaths", json!({ "value": "x" }).as_object().unwrap()).await.is_err());
    e.delete_counter("deaths").await.unwrap();
    assert!(e.delete_counter("deaths").await.is_err());
    assert!(e.counters().is_empty());
}

#[tokio::test]
async fn a_counter_change_updates_overlay_labels_that_show_it() {
    let (e, _d) = engine().await;
    e.create_counter(CounterDef::new("deaths"), 0).await.unwrap();
    let mut o = e
        .db(|s| ferrocast_store::repo::overlays::create(s, "Main", ferrocast_core::overlay::Preset::Blank))
        .await
        .unwrap();
    o.widgets.push(ferrocast_core::overlay::Widget::new(
        "w1",
        ferrocast_core::overlay::WidgetKind::Label,
        (0, 0, 100, 40),
        json!({ "source": "session_follows", "template": "Deaths: {count:deaths}", "theme": "molten" }),
    ));
    let saved = o.clone();
    e.db(move |s| ferrocast_store::repo::overlays::update(s, &saved)).await.unwrap();
    let mut rx = e.subscribe_overlays();
    e.change_counter("deaths", CounterOp::Add(2)).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let f = tokio::time::timeout_at(deadline, rx.recv()).await.expect("no label frame").unwrap();
        let v: Value = serde_json::from_str(&f.text).unwrap();
        if v["type"] == "state" && v["data"]["labels"]["w1"].is_string() {
            assert_eq!(v["data"]["labels"]["w1"], "Deaths: 2");
            break;
        }
    }
}

// ---------------------------------------------------------------- quotes

#[tokio::test]
async fn quotes_from_chat_and_the_dashboard() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let m = person(Platform::Twitch, "Mod", Roles::MODERATOR);
    let v = person(Platform::Twitch, "Viewer", Roles::empty());
    e.ingest(chat_as(&v, "!quote add sneaky viewer")).await;
    e.ingest(chat_as(&v, "!quote")).await;
    said_eventually(&tw, "No quotes yet").await;
    assert!(e.quotes().await.unwrap().is_empty(), "viewers can't add");
    e.ingest(chat_as(&m, "!quote add gg no re")).await;
    said_eventually(&tw, "Added quote #1.").await;
    e.ingest(chat_as(&m, "!quote 1")).await;
    said_eventually(&tw, "Quote #1: \"gg no re\" (Mod,").await;
    e.ingest(chat_as(&m, "!quote 9")).await;
    said_eventually(&tw, "There's no quote #9.").await;
    let q = e.add_quote("from the dashboard", "Streamer").await.unwrap();
    assert_eq!(e.edit_quote(q.id, "edited").await.unwrap().text, "edited");
    assert!(matches!(e.edit_quote(999, "x").await, Err(crate::EngineError::Missing { code: "quote_not_found", .. })));
    assert!(matches!(e.add_quote(" ", "x").await, Err(crate::EngineError::Invalid(_))));
    e.ingest(chat_as(&m, "!quote remove 1")).await;
    said_eventually(&tw, "Removed quote #1.").await;
    assert_eq!(e.quotes().await.unwrap().len(), 1);
    assert!(matches!(e.delete_quote(1).await, Err(crate::EngineError::Missing { .. })));
}

// ---------------------------------------------------------------- modules

#[tokio::test]
async fn modules_answer_and_custom_commands_win() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let fan = person(Platform::Twitch, "Fan", Roles::empty());
    e.ingest(chat_as(&fan, "!8ball will we win?")).await;
    said_eventually(&tw, "@Fan, ").await;
    let m = person(Platform::Twitch, "Mod", Roles::MODERATOR);
    e.ingest(chat_as(&m, "!roll 2d6")).await;
    said_eventually(&tw, "@Mod rolled 2d6:").await;
    e.ingest(chat_as(&m, "!uptime")).await;
    said_eventually(&tw, "We're not live right now.").await;
    e.ingest(chat_as(&fan, "!followage")).await;
    said_eventually(&tw, "Fan has followed for 1 year, 1 month.").await;
    e.ingest(chat_as(&m, "!so @friend")).await;
    said_eventually(&tw, "Go show some love to friend! https://twitch.tv/friend").await;
    // Cooldown: the same viewer at once gets nothing more.
    let before = tw.said().len();
    e.ingest(chat_as(&fan, "!8ball again?")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(tw.said().len(), before, "viewer cooldown");
    // Switched off: silent.
    e.patch_modules(json!({ "dice": { "enabled": false } }).as_object().unwrap()).await.unwrap();
    e.ingest(chat_as(&m, "!roll")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(tw.said().len(), before);
    // A custom !uptime wins over the module.
    let cmd = ferrocast_core::command::Command {
        id: String::new(),
        name: "!uptime".into(),
        aliases: vec![],
        response: "custom uptime".into(),
        access: ferrocast_core::command::Access::Everyone,
        cooldown_s: 0,
        user_cooldown_s: 0,
        platforms: vec![],
        enabled: true,
    };
    e.save_command(cmd).await.unwrap();
    e.ingest(chat_as(&m, "!uptime")).await;
    said_eventually(&tw, "custom uptime").await;
    // Bad settings name the field.
    let err = e.patch_modules(json!({ "roulette": { "win_percent": 0 } }).as_object().unwrap()).await.unwrap_err();
    assert!(err.to_string().starts_with("roulette.win_percent"), "{err}");
    let err = e.patch_modules(json!({ "dice": { "enabled": "yes" } }).as_object().unwrap()).await.unwrap_err();
    assert_eq!(err.to_string(), "dice.enabled: must be true or false.");
    let err = e.patch_modules(json!({ "dice": true }).as_object().unwrap()).await.unwrap_err();
    assert!(err.to_string().starts_with("dice:"));
}

#[tokio::test]
async fn roulette_and_duels_move_points() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    e.patch_modules(json!({ "roulette": { "enabled": true }, "duel": { "enabled": true } }).as_object().unwrap())
        .await
        .unwrap();
    let a = person(Platform::Twitch, "Asha", Roles::MODERATOR);
    let b = person(Platform::Twitch, "Bo", Roles::MODERATOR);
    e.ingest(chat_as(&a, "hi")).await;
    e.ingest(chat_as(&b, "hello")).await;
    e.adjust_points(Platform::Twitch, "asha-id", 1000).await.unwrap();
    e.adjust_points(Platform::Twitch, "bo-id", 1000).await.unwrap();
    e.ingest(chat_as(&a, "!roulette 100")).await;
    said_eventually(&tw, "@Asha ").await;
    let after = e.points(Platform::Twitch, "asha-id").await.unwrap();
    assert!(after == 1100 || after == 900, "{after}");
    e.ingest(chat_as(&a, "!roulette 5")).await;
    said_eventually(&tw, "the smallest bet is 10").await;
    e.ingest(chat_as(&a, "!roulette lots")).await;
    said_eventually(&tw, "bet a number").await;
    e.ingest(chat_as(&a, "!duel @bo 200")).await;
    said_eventually(&tw, "@Bo, Asha challenges you to a duel for 200 points!").await;
    e.ingest(chat_as(&b, "!accept")).await;
    said_eventually(&tw, "wins the duel against").await;
    let total =
        e.points(Platform::Twitch, "asha-id").await.unwrap() + e.points(Platform::Twitch, "bo-id").await.unwrap();
    assert_eq!(total, after + 1000, "a duel moves points, never makes them");
    e.ingest(chat_as(&a, "!duel @asha 10")).await;
    said_eventually(&tw, "you can't duel yourself").await;
    e.ingest(chat_as(&a, "!duel @ghost 10")).await;
    said_eventually(&tw, "I haven't seen @ghost").await;
    e.ingest(chat_as(&a, "!duel @bo 10")).await;
    e.ingest(chat_as(&b, "!deny")).await;
    said_eventually(&tw, "Bo turned down the duel with Asha.").await;
}

#[tokio::test]
async fn watch_time_counts_chatters_while_live() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let fan = person(Platform::Twitch, "Fan", Roles::empty());
    e.ingest(chat_as(&fan, "offline chat")).await;
    assert_eq!(e.credit_watch_time(5).await, 0, "only while live");
    go_live(&e).await;
    e.ingest(chat_as(&fan, "live chat")).await;
    assert_eq!(e.credit_watch_time(5).await, 1);
    e.ingest(chat_as(&fan, "!watchtime")).await;
    said_eventually(&tw, "@Fan has watched for 5 minutes.").await;
    let m = person(Platform::Twitch, "Mod", Roles::MODERATOR);
    e.ingest(chat_as(&m, "!uptime")).await;
    said_eventually(&tw, "We've been live for").await;
}

// ---------------------------------------------------------------- stream info

/// A category typed ("Warzone") goes to each platform as its own ("Call of Duty: Warzone", by
/// its id); YouTube shows Gaming; the preview says the same before anything is sent. Owner,
/// 15 Nov: Twitch and Kick refused "Warzone" and YouTube showed Fortnite.
#[tokio::test]
async fn a_typed_category_becomes_each_platforms_own() {
    use ferrocast_core::stream_info::Category;
    let (e, _d) = engine().await;
    let found = [("33214", "Warzone 2100"), ("512710", "Call of Duty: Warzone"), ("9", "Warzone Tips")];
    // Most watched first, as Twitch and Kick list them.
    let ordered = vec![found[1], found[0], found[2]];
    let tw = Arc::new(Fake { platform: Some(Platform::Twitch), categories: ordered.clone(), ..Default::default() });
    let kick = Arc::new(Fake { platform: Some(Platform::Kick), categories: ordered, ..Default::default() });
    let yt = Fake::new(Platform::Youtube);
    for c in [tw.clone(), kick.clone(), yt.clone()] {
        e.register_connector(c);
    }
    let shown = e.categories_as("warzone").await.unwrap();
    let name = |p: Platform| shown.iter().find(|x| x.platform == p).and_then(|x| x.name.clone());
    assert_eq!(name(Platform::Twitch).as_deref(), Some("Call of Duty: Warzone"));
    assert_eq!(name(Platform::Kick).as_deref(), Some("Call of Duty: Warzone"));
    assert_eq!(name(Platform::Youtube).as_deref(), Some("Gaming"));
    assert!(
        shown
            .iter()
            .find(|x| x.platform == Platform::Youtube)
            .unwrap()
            .note
            .as_deref()
            .unwrap()
            .contains("YouTube Studio")
    );

    let info = StreamInfo {
        title: Some("Death Has a Play Button".into()),
        category: Some(Category { name: "Warzone".into(), ids: Default::default() }),
        ..Default::default()
    };
    let r = e.apply_stream_info(info, None, None).await.unwrap();
    assert_eq!(r.failed, 0, "{:?}", r.results);
    let line = |p: Platform| r.results.iter().find(|x| x.platform == p).unwrap().clone();
    assert_eq!(line(Platform::Twitch).category.as_deref(), Some("Call of Duty: Warzone"));
    assert_eq!(line(Platform::Youtube).category.as_deref(), Some("Gaming"));
    assert_eq!(tw.infos.lock().unwrap()[0].category.as_ref().unwrap().ids.twitch.as_deref(), Some("512710"));
    assert_eq!(kick.infos.lock().unwrap()[0].category.as_ref().unwrap().ids.kick.as_deref(), Some("512710"));
    // Nothing like it: said before sending, and the platform refuses it as before.
    let none =
        Arc::new(Fake { platform: Some(Platform::Twitch), categories: vec![("1", "Fortnite")], ..Default::default() });
    e.register_connector(none);
    let shown = e.categories_as("Warzone").await.unwrap();
    let tw_line = shown.iter().find(|x| x.platform == Platform::Twitch).unwrap();
    assert!(tw_line.name.is_none() && tw_line.note.as_deref().unwrap().contains("no category called"));
    assert!(matches!(e.categories_as("  ").await, Err(crate::EngineError::Invalid(_))));
}

#[test]
fn the_best_category_is_exact_then_most_watched_with_every_word() {
    use super::stream_info::best_category;
    let hit = |name: &str| CategoryHit { id: name.into(), name: name.into(), image_url: None };
    let hits = [hit("Call of Duty: Warzone"), hit("Warzone 2100"), hit("Valorant")];
    let best = |q: &str| best_category(q, &hits).map(|h| h.name.as_str());
    assert_eq!(best("warzone"), Some("Call of Duty: Warzone"), "most watched first, not the shortest");
    assert_eq!(best("WARZONE 2100"), Some("Warzone 2100"), "an exact name wins");
    assert_eq!(best("call of duty warzone"), Some("Call of Duty: Warzone"), "punctuation aside");
    assert_eq!(best("valo"), None, "part of a word isn't enough");
    assert_eq!(best("  "), None);
    assert_eq!(best("Minecraft"), None);
    assert_eq!(best("of"), None, "a small word alone picks nothing");
    assert_eq!(best("the"), None);
}

#[tokio::test]
async fn stream_info_reports_each_platform_and_keeps_history() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    let kick = Arc::new(Fake { platform: Some(Platform::Kick), refuse_scope: true, ..Default::default() });
    e.register_connector(tw.clone());
    e.register_connector(kick.clone());
    let info = StreamInfo { title: Some(" Ranked grind ".into()), language: Some("en".into()), ..Default::default() };
    let r = e.apply_stream_info(info, None, None).await.unwrap();
    assert_eq!((r.ok, r.failed), (1, 1));
    let k = r.results.iter().find(|x| x.platform == Platform::Kick).unwrap();
    let err = k.error.as_ref().unwrap();
    assert_eq!(err.code, "reconnect_needed");
    assert!(err.message.contains("channel:write"), "{}", err.message);
    assert!(k.skipped.iter().any(|s| s.starts_with("language")), "Kick has no language");
    assert_eq!(tw.infos.lock().unwrap()[0].title.as_deref(), Some("Ranked grind"));
    let view = e.stream_info().await.unwrap();
    assert_eq!(view.last.unwrap().info.title.as_deref(), Some("Ranked grind"));
    // Only some platforms.
    let r = e
        .apply_stream_info(
            StreamInfo { title: Some("Twitch only".into()), ..Default::default() },
            Some(vec![Platform::Twitch]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.results.len(), 1);
    // Not connected platform asked for: its own result.
    let r = e
        .apply_stream_info(
            StreamInfo { title: Some("x".into()), ..Default::default() },
            Some(vec![Platform::Youtube]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.results[0].error.as_ref().unwrap().code, "not_connected");
    // Bad input and nowhere to send.
    assert!(matches!(
        e.apply_stream_info(StreamInfo::default(), None, None).await,
        Err(crate::EngineError::Invalid(_))
    ));
    assert!(matches!(
        e.apply_stream_info(
            StreamInfo { title: Some("x".into()), ..Default::default() },
            Some(vec![Platform::Tips]),
            None
        )
        .await,
        Err(crate::EngineError::Invalid(_))
    ));
    e.unregister_connector(Platform::Twitch);
    e.unregister_connector(Platform::Kick);
    assert!(matches!(
        e.apply_stream_info(StreamInfo { title: Some("x".into()), ..Default::default() }, None, None).await,
        Err(crate::EngineError::Refused { status: 422, code: "no_platforms", .. })
    ));
}

#[tokio::test]
async fn youtube_info_set_before_going_live_waits_for_the_broadcast() {
    let (e, _d) = engine().await;
    let yt = Fake::new(Platform::Youtube);
    yt.no_broadcast.store(true, std::sync::atomic::Ordering::Relaxed);
    e.register_connector(yt.clone());
    let info = StreamInfo { title: Some("Finals night".into()), ..Default::default() };
    let r = e.apply_stream_info(info, None, None).await.unwrap();
    let line = &r.results[0];
    assert!(line.ok && line.waiting && line.error.is_none(), "{line:?}");
    assert_eq!(line.applied, vec!["title".to_string()]);
    assert!(e.stream_info_saved().await.unwrap().youtube_pending.is_some());
    // Still no broadcast: it keeps waiting.
    assert!(!e.apply_youtube_pending().await);
    // The stream started and YouTube made its broadcast: put on it, and done.
    yt.no_broadcast.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(e.apply_youtube_pending().await);
    assert_eq!(yt.infos.lock().unwrap().last().unwrap().title.as_deref(), Some("Finals night"));
    let saved = e.stream_info_saved().await.unwrap();
    assert!(saved.youtube_pending.is_none());
    let last = &saved.history[0].results[0];
    assert!(last.ok && !last.waiting, "the history line says it was done: {last:?}");
    // Nothing waits now.
    assert!(e.apply_youtube_pending().await);
}

#[tokio::test]
async fn each_platform_gets_its_own_fields_on_top_of_everywhere() {
    use ferrocast_core::stream_info::PerPlatform;
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    let yt = Fake::new(Platform::Youtube);
    e.register_connector(tw.clone());
    e.register_connector(yt.clone());
    let info = StreamInfo {
        title: Some("Day 41: Immortal or bust".into()),
        tags: Some(vec!["valorant".into()]),
        per: PerPlatform {
            twitch: Some(Box::new(StreamInfo { title: Some("Ranked grind | !socials".into()), ..Default::default() })),
            ..Default::default()
        },
        ..Default::default()
    };
    let r = e.apply_stream_info(info, None, None).await.unwrap();
    assert_eq!((r.ok, r.failed), (2, 0));
    let got = tw.infos.lock().unwrap()[0].clone();
    assert_eq!(got.title.as_deref(), Some("Ranked grind | !socials"));
    assert_eq!(got.tags, Some(vec!["valorant".to_string()]));
    assert!(got.per.is_empty(), "a platform only sees its own merged fields");
    assert_eq!(yt.infos.lock().unwrap()[0].title.as_deref(), Some("Day 41: Immortal or bust"));
    // History and presets keep the per-platform choices.
    let last = e.stream_info().await.unwrap().last.unwrap();
    assert_eq!(last.info.per.twitch.as_ref().and_then(|t| t.title.as_deref()), Some("Ranked grind | !socials"));
}

#[tokio::test]
async fn presets_and_reconnect_hints() {
    use ferrocast_core::stream_info::Preset;
    let (e, _d) = engine().await;
    let p = Preset {
        id: String::new(),
        name: "Valorant ranked".into(),
        info: StreamInfo { title: Some("Ranked".into()), ..Default::default() },
        updated_at: 0,
    };
    let saved = e.save_preset(p.clone(), true).await.unwrap();
    assert!(!saved.id.is_empty());
    assert!(matches!(e.save_preset(p.clone(), true).await, Err(crate::EngineError::Conflict(_))));
    let renamed = Preset { name: "Valorant".into(), ..saved.clone() };
    assert_eq!(e.save_preset(renamed, false).await.unwrap().name, "Valorant");
    let ghost = Preset { id: "nope".into(), ..saved.clone() };
    assert!(matches!(e.save_preset(ghost, false).await, Err(crate::EngineError::Missing { .. })));
    e.delete_preset(&saved.id).await.unwrap();
    assert!(e.delete_preset(&saved.id).await.is_err());
    // A Twitch sign-in from before the editor: connected, but it can't edit.
    let acct = ferrocast_store::repo::settings::Account {
        platform: "twitch".into(),
        user_id: "1".into(),
        login: "me".into(),
        display_name: "Me".into(),
        avatar_url: None,
        scopes: vec!["user:read:chat".into()],
        connected_at: 1,
    };
    e.db(move |s| ferrocast_store::repo::settings::save_account(s, &acct)).await.unwrap();
    e.register_connector(Fake::new(Platform::Twitch));
    let access = e.stream_info_access().await.unwrap();
    let t = access.iter().find(|a| a.platform == Platform::Twitch).unwrap();
    assert!(t.connected && !t.can_edit);
    assert!(t.needs.as_deref().unwrap().contains("channel:manage:broadcast"));
    let y = access.iter().find(|a| a.platform == Platform::Youtube).unwrap();
    assert!(!y.connected && y.needs.as_deref().unwrap().starts_with("Connect YouTube"));
    assert_eq!(e.search_categories(Platform::Twitch, "valo").await.unwrap()[0].name, "valo result");
    assert!(matches!(e.search_categories(Platform::Twitch, " ").await, Err(crate::EngineError::Invalid(_))));
    assert!(matches!(
        e.search_categories(Platform::Kick, "x").await,
        Err(crate::EngineError::Connector(ConnectorError::NotConnected(_)))
    ));
}

// ---------------------------------------------------------------- show

#[tokio::test]
async fn start_show_runs_the_checklist_and_the_countdown_switches_scenes() {
    use ferrocast_core::stream_info::Preset;
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let preset = e
        .save_preset(
            Preset {
                id: String::new(),
                name: "Ranked".into(),
                info: StreamInfo { title: Some("Ranked night".into()), ..Default::default() },
                updated_at: 0,
            },
            true,
        )
        .await
        .unwrap();
    let cfg = json!({
        "preset_id": preset.id, "starting_scene": "Starting Soon", "live_scene": "Gameplay", "countdown_s": 10,
        "ending_scene": "Ending", "replay_buffer": true, "mic_sources": ["Mic"], "cam_sources": ["Webcam"], "discord": false,
        "recap_message": "Thanks {thanks}! ({follows} follows)"
    });
    e.patch_show_config(cfg.as_object().unwrap()).await.unwrap();
    // A muted mic fails the pre-flight; the one-click fix unmutes it.
    obs.lock().unwrap().inputs[0].muted = true;
    let pf = e.preflight().await;
    assert!(!pf.ready);
    let mic = pf.checks.iter().find(|c| c.id == "mic:Mic").unwrap();
    assert_eq!(mic.fix.as_ref().unwrap().href, "action:unmute:Mic");
    assert!(matches!(e.start_show(false).await, Err(crate::EngineError::Refused { code: "preflight_failed", .. })));
    let pf = e.preflight_fix("action:unmute:Mic".trim_start_matches("action:")).await.unwrap();
    assert!(pf.ready, "{:?}", pf.checks);
    assert!(!obs.lock().unwrap().inputs[0].muted);
    e.queue_pause().await;
    let run = e.start_show(false).await.unwrap();
    assert_eq!(run.phase, super::show::Phase::Countdown);
    let ids: Vec<(&str, &str)> = run.steps.iter().map(|s| (s.id.as_str(), s.status.as_str())).collect();
    assert_eq!(
        ids,
        vec![
            ("stream_info", "done"),
            ("replay", "done"),
            ("starting_scene", "done"),
            ("alerts", "done"),
            ("bot", "done"),
            ("countdown", "waiting")
        ]
    );
    assert_eq!(tw.infos.lock().unwrap()[0].title.as_deref(), Some("Ranked night"));
    assert!(!e.queue().await.paused, "alerts back on");
    assert!(obs.lock().unwrap().replay_active);
    assert_eq!(obs.lock().unwrap().current, "Starting Soon");
    assert!(matches!(e.start_show(true).await, Err(crate::EngineError::Conflict(_))), "one show at a time");
    // Timers on screen get the countdown's end, so they reach zero with the switch.
    let o = e.create_overlay("Starting", ferrocast_core::overlay::Preset::Blank).await.unwrap();
    let snap = e.overlay_snapshot(&e.overlay(&o.id).await.unwrap()).await.unwrap();
    assert_eq!(snap["state"]["show"]["countdown_ends_at"].as_i64(), run.countdown_ends_at);
    let live = e.skip_countdown().await.unwrap();
    let snap = e.overlay_snapshot(&e.overlay(&o.id).await.unwrap()).await.unwrap();
    assert!(snap["state"]["show"]["countdown_ends_at"].is_null(), "no countdown once live");
    assert_eq!(live.phase, super::show::Phase::Live);
    assert_eq!(obs.lock().unwrap().current, "Gameplay");
    assert!(matches!(e.skip_countdown().await, Err(crate::EngineError::Missing { code: "no_countdown", .. })));
    let ended = e.end_show().await.unwrap();
    assert_eq!(ended.phase, super::show::Phase::Ended);
    assert_eq!(obs.lock().unwrap().current, "Ending");
    said_eventually(&tw, "Thanks everyone who stopped by! (0 follows)").await;
    // A new show can start once the last one ended.
    assert!(e.start_show(true).await.is_ok());
}

#[tokio::test]
async fn the_countdown_reaches_zero_by_itself() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    e.patch_show_config(json!({ "live_scene": "Gameplay", "countdown_s": 10, "discord": false }).as_object().unwrap())
        .await
        .unwrap();
    let run = e.start_show(true).await.unwrap();
    assert_eq!(run.phase, super::show::Phase::Countdown);
    // Pull the end in so the test doesn't wait 10 s: the loop wakes on the change.
    e.set_countdown_remaining_for_test(Duration::from_millis(50));
    eventually(|| obs.lock().unwrap().current == "Gameplay").await;
    eventually(|| e.show_run().is_some_and(|r| r.phase == super::show::Phase::Live)).await;
    let c = e.start_show(true).await;
    assert!(c.is_err(), "still live");
    // Cancel works only during a countdown.
    assert!(e.cancel_countdown().is_err());
}

#[tokio::test]
async fn with_obs_closed_the_preflight_says_so_and_steps_fail_cleanly() {
    let (e, _d) = engine().await;
    without_obs(&e).await;
    e.patch_show_config(
        json!({ "starting_scene": "Starting Soon", "countdown_s": 0, "discord": true }).as_object().unwrap(),
    )
    .await
    .unwrap();
    let pf = e.preflight().await;
    let obs = pf.checks.iter().find(|c| c.id == "obs").unwrap();
    assert_eq!(obs.status, ferrocast_core::show::CheckStatus::Fail);
    // The Studio is what to start (OBS is the fallback).
    assert_eq!(obs.fix.as_ref().unwrap().href, "#/studio/golive");
    assert!(pf.checks.iter().any(|c| c.id == "discord"), "no webhook is a warning");
    assert!(pf.checks.iter().any(|c| c.id == "platforms"));
    let run = e.start_show(true).await.unwrap();
    let scene = run.steps.iter().find(|s| s.id == "starting_scene").unwrap();
    assert_eq!(scene.status, "failed");
    assert!(scene.detail.contains("Studio isn't started"), "{}", scene.detail);
    assert_eq!(run.steps.iter().find(|s| s.id == "discord").unwrap().status, "skipped");
    assert!(e.patch_show_config(json!({ "countdown_s": 5 }).as_object().unwrap()).await.is_err());
    assert!(e.patch_show_config(json!({ "preset_id": "ghost" }).as_object().unwrap()).await.is_err());
}

// ---------------------------------------------------------------- OBS helpers

#[tokio::test]
async fn scenes_sources_brb_and_chat_switching() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let scenes = e.obs_scenes().await.unwrap();
    assert_eq!(scenes.scenes.len(), 4);
    e.switch_scene("Gameplay").await.unwrap();
    assert!(matches!(
        e.switch_scene("Nope").await,
        Err(crate::EngineError::Refused { status: 422, code: "obs_refused", .. })
    ));
    assert!(matches!(e.switch_scene("").await, Err(crate::EngineError::Invalid(_))));
    let cam = scenes.scenes[1].items.iter().find(|i| i.source == "Webcam").unwrap().id;
    e.set_source_visible("Gameplay", cam, false).await.unwrap();
    assert!(!obs.lock().unwrap().scenes[1].items[1].enabled);
    // BRB: no scene picked yet.
    assert!(matches!(e.set_brb(true).await, Err(crate::EngineError::Refused { code: "no_brb_scene", .. })));
    e.patch_scenes_config(
        json!({ "brb_scene": "BRB", "brb_mute": ["Mic"], "chat_enabled": true, "chat_allowed": ["Gameplay", "Just Chatting"] }).as_object().unwrap(),
    )
    .await
    .unwrap();
    e.set_brb(true).await.unwrap();
    assert_eq!(obs.lock().unwrap().current, "BRB");
    assert!(obs.lock().unwrap().inputs[0].muted);
    e.set_brb(false).await.unwrap();
    assert_eq!(obs.lock().unwrap().current, "Gameplay", "back where we were");
    assert!(!obs.lock().unwrap().inputs[0].muted);
    // !scene from mods, only allowed scenes; viewers are ignored.
    let m = person(Platform::Twitch, "Mod", Roles::MODERATOR);
    e.ingest(chat_as(&m, "!scene ending")).await;
    said_eventually(&tw, "\"ending\" isn't a scene mods can switch to.").await;
    e.ingest(chat_as(&person(Platform::Twitch, "V", Roles::empty()), "!scene just")).await;
    e.ingest(chat_as(&m, "!brb")).await;
    eventually(|| obs.lock().unwrap().current == "BRB").await;
    e.ingest(chat_as(&m, "!back")).await;
    eventually(|| obs.lock().unwrap().current == "Gameplay").await;
    assert!(!obs.lock().unwrap().switches.iter().any(|s| s == "Just Chatting"), "the viewer's !scene did nothing");
    assert!(
        e.patch_scenes_config(json!({ "brb_on_ads": true, "brb_scene": null }).as_object().unwrap()).await.is_err()
    );
}

#[tokio::test]
async fn clip_that_saves_the_replay_buffer_with_a_marker() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let err = e.clip_that(None).await.unwrap_err();
    assert!(err.to_string().contains("replay buffer isn't running"), "{err}");
    obs.lock().unwrap().replay_active = true;
    let c = e.clip_that(Some("Ace!")).await.unwrap();
    assert!(c.saved && c.marker.clip);
    assert_eq!(c.marker.kind, MomentKind::Clip);
    assert_eq!(c.path.as_deref(), Some("/videos/Replay 1.mkv"));
    let m = person(Platform::Twitch, "Mod", Roles::MODERATOR);
    e.ingest(chat_as(&m, "!clip")).await;
    said_eventually(&tw, "Clipped!").await;
    assert_eq!(obs.lock().unwrap().replay_saves, 2);
    e.ingest(chat_as(&m, "!clip")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(obs.lock().unwrap().replay_saves, 2, "!clip has a cooldown");
    let markers = e.markers(Some(0)).await.unwrap();
    assert_eq!(markers.iter().filter(|m| m.kind == MomentKind::Clip).count(), 2);
}

#[tokio::test]
async fn health_turns_obs_numbers_into_warnings_and_the_watcher_runs() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let first = e.check_obs_health().await.unwrap();
    assert!(first.warnings.is_empty());
    let mut viewer_wake = e.inner.viewer_wake.subscribe();
    let _ = viewer_wake.borrow_and_update();
    {
        let mut s = obs.lock().unwrap();
        s.streaming = true;
        s.stream_total = 1000;
        s.stream_skipped = 100;
        s.cpu = 95.0;
    }
    let h = e.check_obs_health().await.unwrap();
    assert!(viewer_wake.has_changed().unwrap_or(false), "OBS streaming start must wake viewer poller");
    let ids: Vec<&str> = h.warnings.iter().map(|w| w.id.as_str()).collect();
    assert!(ids.contains(&"dropped") && ids.contains(&"cpu"), "{ids:?}");
    assert_eq!(e.obs_health().unwrap().dropped_pct, 10.0);
    let mut live = e.subscribe_live();
    e.watch_obs_health();
    e.watch_obs_health(); // once per engine
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let f = tokio::time::timeout_at(deadline, live.recv()).await.expect("no health frame").unwrap();
        if f.text.contains("\"type\":\"obs_health\"") {
            break;
        }
    }
    without_obs(&e).await;
    assert!(matches!(e.check_obs_health().await, Err(crate::EngineError::Refused { code: "obs_unreachable", .. })));
}

#[tokio::test]
async fn an_ad_break_switches_to_brb_when_asked() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    e.switch_scene("Gameplay").await.unwrap();
    e.patch_scenes_config(json!({ "brb_scene": "BRB", "brb_on_ads": true }).as_object().unwrap()).await.unwrap();
    e.ingest(Event::live(Platform::Twitch, Some("ad-1".into()), Millis(0), EventKind::AdBreak { seconds: 30 })).await;
    eventually(|| obs.lock().unwrap().current == "BRB").await;
}

// ---------------------------------------------------------------- moments

fn tip(minor: i64, id: &str) -> Event {
    Event::live(
        Platform::Tips,
        Some(id.into()),
        Millis(0),
        EventKind::Tip {
            actor: Actor::named(Platform::Tips, "Asha"),
            money: Money::new(minor, "INR"),
            message: Some("love the stream".into()),
            provider: TipProvider::Razorpay,
            payment_ref: id.into(),
            status: PaymentStatus::Captured,
        },
    )
}

#[tokio::test]
async fn big_moments_pin_in_the_lane_and_mark_the_timeline() {
    let (e, _d) = engine().await;
    e.patch_settings(json!({ "currency": "INR" }).as_object().unwrap()).await.unwrap();
    let mut live = e.subscribe_live();
    go_live(&e).await;
    e.ingest(tip(10_000, "small")).await;
    assert!(e.lane().is_empty(), "₹100 is below the ₹500 default");
    e.ingest(tip(200_000, "big")).await;
    let lane = e.lane();
    assert_eq!(lane.len(), 1);
    assert_eq!(lane[0].title, "Asha tipped ₹2,000");
    assert_eq!(lane[0].kind, MomentKind::Tip);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let f = tokio::time::timeout_at(deadline, live.recv()).await.expect("no lane frame").unwrap();
        if f.text.contains("\"type\":\"lane\"") {
            let v: Value = serde_json::from_str(&f.text).unwrap();
            assert_eq!(v["data"]["added"]["title"], "Asha tipped ₹2,000");
            assert_eq!(v["data"]["sound"], "chime");
            break;
        }
    }
    let markers = e.markers(None).await.unwrap();
    assert_eq!(markers.len(), 1);
    assert!(markers[0].offset_ms.is_some(), "tied to the live stream");
    // A first-time chatter is pinned but not marked.
    let mut newbie = person(Platform::Twitch, "Newbie", Roles::FIRST_TIME);
    newbie.id = Some("newbie-1".into());
    e.ingest(chat_as(&newbie, "hello!")).await;
    assert_eq!(e.lane()[0].kind, MomentKind::FirstChatter);
    assert_eq!(e.markers(None).await.unwrap().len(), 1);
    // Dismiss one, then everything.
    let id = e.lane()[0].id.clone();
    assert_eq!(e.dismiss_lane(&id).unwrap().len(), 1);
    assert!(matches!(e.dismiss_lane(&id), Err(crate::EngineError::Missing { code: "lane_item_not_found", .. })));
    assert!(e.dismiss_all_lane().is_empty());
    // Tests never pin.
    let mut t = tip(900_000, "test");
    t.origin = Origin::Test;
    e.ingest(t).await;
    assert!(e.lane().is_empty());
}

#[tokio::test]
async fn markers_export_as_csv_and_text() {
    let (e, _d) = engine().await;
    e.add_marker_now(MomentKind::Manual, "=cmd|' /C calc'!A0", None, false).await.unwrap();
    e.add_marker_now(MomentKind::Raid, "Bo raided", Some(Platform::Twitch), true).await.unwrap();
    let (ct, name, body) = e.export_markers("csv", Some(0)).await.unwrap();
    assert!(ct.starts_with("text/csv"));
    assert!(name.starts_with("ferrocast-markers-") && name.ends_with(".csv"));
    assert!(body.contains("\"'=cmd|' /C calc'!A0\""), "formulas are defused: {body}");
    let (ct, _, body) = e.export_markers("txt", Some(0)).await.unwrap();
    assert!(ct.starts_with("text/plain"));
    assert!(body.contains("Bo raided [clip saved]"));
    assert!(matches!(e.export_markers("pdf", None).await, Err(crate::EngineError::Invalid(_))));
    assert!(matches!(e.markers(Some(crate::now().0 + 60_000)).await, Err(crate::EngineError::Invalid(_))));
    let id = e.markers(Some(0)).await.unwrap()[0].id;
    e.delete_marker(id).await.unwrap();
    assert!(matches!(e.delete_marker(id).await, Err(crate::EngineError::Missing { code: "marker_not_found", .. })));
    let err = e.patch_moments_config(json!({ "sound": "airhorn" }).as_object().unwrap()).await.unwrap_err();
    assert!(err.to_string().starts_with("sound:"));
}

/// A 30 s clip looked at twice a second: 60 pictures in batches, the frame on the right.
#[tokio::test]
async fn a_clip_is_looked_at_in_batches_to_fill_the_frame() {
    let Some(ffmpeg) = ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg"]
        .iter()
        .map(std::path::PathBuf::from)
        .find(|p| p.is_file())
    else {
        return;
    };
    let (e, d) = engine().await;
    let studio = Arc::new(FakeStudio::default());
    e.set_studio_host(studio.clone());
    let clip = d.path().join("clip.mp4");
    let ok = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=10:duration=30"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(ok.success());
    let expr = e.clip_focus(&ffmpeg, &clip).await.expect("a path");
    assert_eq!(*studio.focus_batches.lock().unwrap(), [40, 20]);
    assert!(expr.contains("0.8000"), "{expr}");
}

#[tokio::test]
async fn the_streams_health_is_scored_while_live() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio::default());
    e.set_studio_host(studio.clone());
    // Not live yet: no score.
    assert!(e.studio_stats().await.unwrap().get("health").is_none());
    e.health_tick().await;
    e.health_tick().await;
    let h = e.studio_stats().await.unwrap()["health"].clone();
    assert_eq!((h["score"].as_u64(), h["verdict"].as_str()), (Some(100), Some("great")));
    // 18 frames drawn late out of the 360 since the first look: 5% costs 20.
    *studio.lagged.lock().unwrap() = 18;
    e.health_tick().await;
    let h = e.studio_stats().await.unwrap()["health"].clone();
    assert_eq!((h["score"].as_u64(), h["verdict"].as_str()), (Some(80), Some("good")));
    let reason = h["reason"].as_str().unwrap();
    assert!(reason.contains("busy") || reason.contains("keep up"), "{reason}");
}

#[tokio::test]
async fn a_scene_change_while_live_is_a_chapter() {
    let (e, _d) = engine().await;
    go_live(&e).await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Starting".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.scene_chapter_tick().await;
    e.scene_chapter_tick().await;
    *studio.current.lock().unwrap() = "Gameplay".into();
    e.scene_chapter_tick().await;
    let scenes: Vec<String> =
        e.markers(None).await.unwrap().into_iter().filter(|m| m.kind == MomentKind::Scene).map(|m| m.label).collect();
    assert_eq!(scenes, ["Starting", "Gameplay"], "one per change");
    // Two scenes seconds apart make one chapter: YouTube wants three, and says so.
    let err = e.export_markers("youtube", None).await.unwrap_err();
    assert!(err.to_string().contains("at least 3"), "{err}");
    // Markers off: no scene chapters.
    e.patch_moments_config(json!({ "markers": false }).as_object().unwrap()).await.unwrap();
    *studio.current.lock().unwrap() = "Chat".into();
    e.scene_chapter_tick().await;
    assert!(!e.markers(None).await.unwrap().iter().any(|m| m.label == "Chat"));
}

#[tokio::test]
async fn a_chat_spike_while_live_is_marked() {
    let (e, _d) = engine().await;
    go_live(&e).await;
    e.patch_moments_config(json!({ "spike_min": 5, "spike_factor": 2 }).as_object().unwrap()).await.unwrap();
    // Seed a quiet minute directly into the meter, then a burst through the pipeline.
    {
        let mut m = e.studio().spike.lock().unwrap();
        let t = crate::now().0;
        for i in 0..12 {
            m.message(t - 60_000 + i * 5_000, 2, 5);
        }
    }
    let fan = person(Platform::Twitch, "Fan", Roles::empty());
    for i in 0..12 {
        e.ingest(chat_as(&fan, &format!("pog {i}"))).await;
    }
    let markers = e.markers(None).await.unwrap();
    assert!(markers.iter().any(|m| m.kind == MomentKind::ChatSpike), "{markers:?}");
}

#[tokio::test]
async fn a_mod_changes_the_title_from_chat_in_the_background() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let m = person(Platform::Twitch, "Mod", Roles::MODERATOR);
    e.ingest(chat_as(&m, "!title Speedrun night")).await;
    said_eventually(&tw, "Title updated on Twitch.").await;
    assert_eq!(tw.infos.lock().unwrap()[0].title.as_deref(), Some("Speedrun night"));
    let v = person(Platform::Twitch, "Viewer", Roles::empty());
    e.ingest(chat_as(&v, "!title")).await;
    said_eventually(&tw, "Title: Speedrun night").await;
    // Twice the same platform is one push.
    let r = e
        .apply_stream_info(
            StreamInfo { title: Some("x".into()), ..Default::default() },
            Some(vec![Platform::Twitch, Platform::Kick, Platform::Twitch]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r.results.len(), 2);
}

#[tokio::test]
async fn description_and_thumbnail_go_to_youtube_and_are_skipped_elsewhere() {
    let (e, _d) = engine().await;
    let tw = Fake::new(Platform::Twitch);
    let yt = Fake::new(Platform::Youtube);
    e.register_connector(tw.clone());
    e.register_connector(yt.clone());
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 64]].concat();
    let media = e.db(move |s| Ok(ferrocast_store::repo::media::save(s, "thumb.png", &png).unwrap())).await.unwrap();
    // Only YouTube's fields: Twitch isn't called, and says why.
    let info = StreamInfo {
        description: Some("Ranked all night\n!discord".into()),
        thumbnail: Some(media.id.clone()),
        ..Default::default()
    };
    let r = e.apply_stream_info(info, None, None).await.unwrap();
    assert_eq!((r.ok, r.failed), (2, 0));
    let t = r.results.iter().find(|x| x.platform == Platform::Twitch).unwrap();
    assert!(t.applied.is_empty());
    assert!(t.skipped.iter().any(|s| s.starts_with("description")), "{:?}", t.skipped);
    assert!(t.skipped.iter().any(|s| s.starts_with("thumbnail")), "{:?}", t.skipped);
    assert!(tw.infos.lock().unwrap().is_empty(), "nothing Twitch takes, so no call");
    let y = r.results.iter().find(|x| x.platform == Platform::Youtube).unwrap();
    assert_eq!(y.applied, vec!["description", "thumbnail"]);
    assert_eq!(yt.infos.lock().unwrap()[0].description.as_deref(), Some("Ranked all night\n!discord"));
    assert!(yt.infos.lock().unwrap()[0].thumbnail.is_none(), "the id never reaches a platform");
    assert_eq!(yt.thumbs.lock().unwrap()[0], (72, "image/png".to_string()));
    // A title too: Twitch gets the title only.
    let info = StreamInfo { title: Some("Ranked".into()), description: Some("d".into()), ..Default::default() };
    e.apply_stream_info(info, None, None).await.unwrap();
    let sent = tw.infos.lock().unwrap()[0].clone();
    assert_eq!((sent.title.as_deref(), sent.description), (Some("Ranked"), None));
    // A picture that's gone: YouTube's thumbnail fails with the reason, alone it's an error.
    let info = StreamInfo { thumbnail: Some("gone".into()), ..Default::default() };
    let r = e.apply_stream_info(info, Some(vec![Platform::Youtube]), None).await.unwrap();
    let y = &r.results[0];
    assert!(!y.ok);
    assert!(y.error.as_ref().unwrap().message.contains("media library"), "{:?}", y.error);
    // With a title it still counts, and says what happened to the picture.
    let info = StreamInfo { title: Some("t".into()), thumbnail: Some("gone".into()), ..Default::default() };
    let r = e.apply_stream_info(info, Some(vec![Platform::Youtube]), None).await.unwrap();
    assert!(r.results[0].ok);
    assert!(r.results[0].skipped.iter().any(|s| s.starts_with("thumbnail:")), "{:?}", r.results[0].skipped);
    // Validation.
    let long = StreamInfo { description: Some("x".repeat(5001)), ..Default::default() };
    assert!(matches!(e.apply_stream_info(long, None, None).await, Err(crate::EngineError::Invalid(_))));
    let angle = StreamInfo { description: Some("<b>hi</b>".into()), ..Default::default() };
    assert!(matches!(e.apply_stream_info(angle, None, None).await, Err(crate::EngineError::Invalid(_))));
}

#[tokio::test]
async fn the_show_can_start_and_stop_streaming_in_obs() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let cfg = json!({ "start_stream": true, "stop_stream": true, "stop_delay_s": 0, "discord": false, "recap_message": null });
    e.patch_show_config(cfg.as_object().unwrap()).await.unwrap();
    let run = e.start_show(true).await.unwrap();
    let s = run.steps.iter().find(|s| s.id == "stream").unwrap();
    assert_eq!(s.status, "done", "{s:?}");
    assert!(obs.lock().unwrap().streaming);
    assert!(e.obs_streaming().await.unwrap());
    let ended = e.end_show().await.unwrap();
    assert_eq!(ended.steps.iter().find(|s| s.id == "stop_stream").unwrap().status, "done");
    assert!(!obs.lock().unwrap().streaming);
    // With a delay it waits, then stops.
    let cfg = json!({ "stop_delay_s": 1 });
    e.patch_show_config(cfg.as_object().unwrap()).await.unwrap();
    e.start_show(true).await.unwrap();
    let ended = e.end_show().await.unwrap();
    assert_eq!(ended.steps.iter().find(|s| s.id == "stop_stream").unwrap().status, "waiting");
    assert!(obs.lock().unwrap().streaming, "not yet");
    eventually(|| !obs.lock().unwrap().streaming).await;
    eventually(|| e.show_run().unwrap().steps.iter().any(|s| s.id == "stop_stream" && s.status == "done")).await;
    // Going live again before the delay keeps the new stream running.
    let cfg = json!({ "stop_delay_s": 2 });
    e.patch_show_config(cfg.as_object().unwrap()).await.unwrap();
    e.start_show(true).await.unwrap();
    e.end_show().await.unwrap();
    e.start_show(true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert!(obs.lock().unwrap().streaming, "the old show's stop didn't touch the new stream");
    // The plain buttons, and OBS without a stream key.
    assert!(!e.obs_set_streaming(false).await.unwrap());
    assert!(e.obs_set_streaming(true).await.unwrap());
    e.obs_set_streaming(false).await.unwrap();
    obs.lock().unwrap().stream_unconfigured = true;
    let err = e.obs_set_streaming(true).await.unwrap_err().to_string();
    assert!(err.contains("stream key"), "{err}");
    assert!(matches!(
        e.patch_show_config(json!({ "stop_delay_s": 601 }).as_object().unwrap()).await,
        Err(crate::EngineError::Invalid(_))
    ));
}

#[tokio::test]
async fn ending_the_show_now_skips_the_stop_delay() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let cfg = json!({ "start_stream": true, "stop_stream": true, "stop_delay_s": 1, "discord": false });
    e.patch_show_config(cfg.as_object().unwrap()).await.unwrap();
    let step =
        |r: &crate::studio::show::ShowRun| r.steps.iter().find(|s| s.id == "stop_stream").map(|s| s.status.clone());
    // On a show running: the ending is done and the stream stops with it.
    e.start_show(true).await.unwrap();
    let ended = e.end_show_with(true).await.unwrap();
    assert_eq!(step(&ended).as_deref(), Some("done"));
    assert!(!obs.lock().unwrap().streaming);
    // On a show already ending: only the stop comes forward; the thank-you isn't said twice.
    e.start_show(true).await.unwrap();
    let ending = e.end_show().await.unwrap();
    assert_eq!(step(&ending).as_deref(), Some("waiting"));
    let said = tw.said().len();
    let stopped = e.end_show_with(true).await.unwrap();
    assert_eq!(step(&stopped).as_deref(), Some("done"));
    assert_eq!(stopped.id, ending.id, "the same show");
    assert!(!obs.lock().unwrap().streaming);
    assert_eq!(tw.said().len(), said, "one thank-you");
    // The delayed stop of the stopped show doesn't touch a stream started since.
    e.start_show(true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(obs.lock().unwrap().streaming, "the old show's waiting stop did nothing");
    // The show not stopping streams by itself: now still stops it (the streamer pressed Stop).
    e.patch_show_config(json!({ "stop_stream": false }).as_object().unwrap()).await.unwrap();
    let ended = e.end_show().await.unwrap();
    assert!(step(&ended).is_none() && obs.lock().unwrap().streaming, "by default it stays on");
    let ended = e.end_show_with(true).await.unwrap();
    assert_eq!(step(&ended).as_deref(), Some("done"));
    assert!(!obs.lock().unwrap().streaming);
}

#[tokio::test]
async fn at_zero_runs_only_the_actions_that_are_on() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let tw = Fake::new(Platform::Twitch);
    e.register_connector(tw.clone());
    let cfg = json!({
        "starting_scene": "Starting Soon", "live_scene": "Gameplay", "countdown_s": 10, "mic_sources": ["Mic"],
        "discord": false,
        "at_zero": { "switch": true, "unmute": true, "record": true, "chat": "We're live!", "marker": true }
    });
    e.patch_show_config(cfg.as_object().unwrap()).await.unwrap();
    obs.lock().unwrap().inputs[0].muted = true;
    e.start_show(true).await.unwrap();
    let live = e.skip_countdown().await.unwrap();
    let got: Vec<(&str, &str)> = live.steps.iter().map(|s| (s.id.as_str(), s.status.as_str())).collect();
    for want in [("live_scene", "done"), ("zero_unmute", "done"), ("zero_record", "done"), ("zero_chat", "done")] {
        assert!(got.contains(&want), "{want:?} in {got:?}");
    }
    assert!(!got.iter().any(|(id, _)| *id == "zero_stream"), "off: not run");
    assert!(!obs.lock().unwrap().inputs[0].muted);
    assert!(obs.lock().unwrap().recording);
    assert!(tw.said().iter().any(|s| s == "We're live!"));
    e.end_show().await.unwrap();

    // Switching off: the countdown needs no live scene, and OBS stays where it is.
    let off = json!({ "live_scene": null, "at_zero": { "switch": false, "marker": false } });
    e.patch_show_config(off.as_object().unwrap()).await.unwrap();
    obs.lock().unwrap().current = "Starting Soon".into();
    e.start_show(true).await.unwrap();
    let live = e.skip_countdown().await.unwrap();
    assert!(!live.steps.iter().any(|s| s.id == "live_scene"));
    assert_eq!(obs.lock().unwrap().current, "Starting Soon");

    // A bad chat line is refused with the field.
    let bad = json!({ "at_zero": { "chat": "" } });
    assert!(
        matches!(e.patch_show_config(bad.as_object().unwrap()).await, Err(crate::EngineError::Invalid(m)) if m.starts_with("at_zero.chat"))
    );
}

// ---------------------------------------------------------------- the Studio drives the show

/// A running Studio with three scenes, a muted mic and a hidden camera in "Live".
#[derive(Debug, Default)]
struct FakeStudio {
    acts: Mutex<Vec<String>>,
    current: Mutex<String>,
    muted: Mutex<bool>,
    streaming: Mutex<bool>,
    /// The Studio isn't running (it crashed).
    studio_down: Mutex<bool>,
    /// The next stream starts fail (the ingest refuses).
    stream_fails: Mutex<bool>,
    /// The camera shown in its scene.
    cam_shown: Mutex<bool>,
    /// What the mic hears (dBFS), and whether the camera's picture is black.
    mic_db: Mutex<f32>,
    /// What the mic hears before its mute and fader (default: `mic_db`).
    mic_input: Mutex<Option<f32>>,
    cam_black: Mutex<bool>,
    /// How many pictures each `focus` call got.
    focus_batches: Mutex<Vec<usize>>,
    /// The engine's frames so far (each stats call is two seconds more), and those drawn late.
    frames: Mutex<u64>,
    lagged: Mutex<u64>,
    /// A scene with nothing in it (its source count is given only when this is set).
    empty_scene: Mutex<Option<String>>,
    /// Per-scene item list overrides for deep emptiness tests.
    scene_items: Mutex<std::collections::HashMap<String, Value>>,
    /// What the recording's stats say now (null: no recording).
    record_now: Mutex<serde_json::Value>,
    /// Broken sidechain loops reported in `stats()`.
    sidechain_cycles: Mutex<Vec<serde_json::Value>>,
    /// A second, unmuted mic ("Desk") speaking at -15.
    two_mics: Mutex<bool>,
    /// How many acts the engine has made on the Studio's thread.
    act_calls: Mutex<usize>,
}

impl FakeStudio {
    /// What the meters say now.
    fn levels_json(&self) -> Value {
        let db = *self.mic_db.lock().unwrap();
        let input = self.mic_input.lock().unwrap().unwrap_or(db);
        let mut v = json!({ "Mic": { "peak": [db, db], "magnitude": [db, db], "input_peak": [input, input] } });
        if *self.two_mics.lock().unwrap() {
            v["Desk"] = json!({ "peak": [-15.0, -15.0], "magnitude": [-15.0, -15.0], "input_peak": [-15.0, -15.0] });
        }
        v
    }

    /// The Studio's answer to one act (not counted: the engine's calls are, in `act`).
    fn fake_act<'a>(
        &'a self,
        act: crate::studio_host::StudioAct,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            use crate::studio_host::StudioAct as A;
            let lock = |m: &Mutex<String>| m.lock().unwrap().clone();
            Ok(match act {
                A::Scenes => match self.empty_scene.lock().unwrap().clone() {
                    None => json!({
                        "current": lock(&self.current),
                        "scenes": [{ "name": "Starting" }, { "name": "Live" }, { "name": "BRB" }],
                    }),
                    Some(empty) => {
                        let scenes: Vec<Value> = ["Starting", "Live", "BRB"]
                            .iter()
                            .map(|n| json!({ "name": n, "items": if *n == empty { 0 } else { 2 } }))
                            .collect();
                        json!({ "current": lock(&self.current), "scenes": scenes })
                    }
                },
                A::SetCurrent { scene } => {
                    self.acts.lock().unwrap().push(format!("scene {scene}"));
                    *self.current.lock().unwrap() = scene;
                    Value::Null
                }
                A::Audio { .. } => {
                    let mut rows = vec![
                        json!({ "name": "Mic", "kind": "coreaudio_input_capture", "volume_db": 0.0, "muted": *self.muted.lock().unwrap() }),
                        json!({ "name": "Desktop", "kind": "coreaudio_output_capture", "channel": 1, "muted": false }),
                    ];
                    if *self.two_mics.lock().unwrap() {
                        rows.push(
                        json!({ "name": "Desk", "kind": "coreaudio_input_capture", "volume_db": 0.0, "muted": false }),
                    );
                    }
                    Value::Array(rows)
                }
                A::SetAudio { name, change } => {
                    if let Some(m) = change.muted {
                        self.acts.lock().unwrap().push(format!("mute {name} {m}"));
                        *self.muted.lock().unwrap() = m;
                    }
                    Value::Null
                }
                A::Items { scene } => {
                    if let Some(v) = self.scene_items.lock().unwrap().get(&scene) {
                        v.clone()
                    } else if self.empty_scene.lock().unwrap().as_deref() == Some(scene.as_str()) {
                        json!([])
                    } else if scene == "Live" {
                        json!([{ "id": 7, "name": "Camera", "kind": "av_capture_input", "visible": *self.cam_shown.lock().unwrap() }])
                    } else {
                        json!([{ "id": 1, "name": "Bg", "kind": "image_source", "visible": true }])
                    }
                }
                A::Levels { .. } => self.levels_json(),
                A::Look { .. } => {
                    let black = *self.cam_black.lock().unwrap();
                    json!({ "Camera": { "luma": if black { 2 } else { 120 }, "spread": if black { 1 } else { 40 }, "sig": 1 } })
                }
                A::EditItem { scene, id, edit } => {
                    self.acts.lock().unwrap().push(format!("edit {scene} {id} {edit:?}"));
                    if id == 7 {
                        match edit {
                            crate::studio_host::ItemEdit::Show => *self.cam_shown.lock().unwrap() = true,
                            crate::studio_host::ItemEdit::Hide => *self.cam_shown.lock().unwrap() = false,
                            _ => {}
                        }
                    }
                    Value::Null
                }
                A::WatchSnapshot => {
                    // As the real one: the scenes, the on-air scene's sounds and its items (and the
                    // scenes inside it), read together: one call from the engine's side.
                    let scenes = self.fake_act(A::Scenes).await?;
                    let current = scenes["current"].as_str().unwrap_or_default().to_string();
                    let audio = self.fake_act(A::Audio { scene: current.clone(), canvas: Default::default() }).await?;
                    let items = self.fake_act(A::Items { scene: current.clone() }).await?;
                    json!({ "scenes": scenes, "audio": audio, "items": { current: items } })
                }
                other => return Err(format!("not faked: {other:?}")),
            })
        })
    }
}

#[async_trait]
impl crate::studio_host::StudioHost for FakeStudio {
    async fn record_stats(&self) -> Result<serde_json::Value, String> {
        Ok(self.record_now.lock().unwrap().clone())
    }
    async fn status(&self) -> crate::studio_host::StudioStatus {
        crate::studio_host::StudioStatus {
            available: true,
            running: !*self.studio_down.lock().unwrap(),
            ..Default::default()
        }
    }
    async fn start(&self) -> Result<crate::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn stop(&self) -> Result<crate::studio_host::StudioStatus, String> {
        if *self.studio_down.lock().unwrap() {
            return Ok(self.status().await);
        }
        Err("no".into())
    }
    async fn kinds(&self) -> Result<Value, String> {
        Ok(json!({ "inputs": [] }))
    }
    async fn options(&self, _kind: String) -> Result<Value, String> {
        Ok(json!([]))
    }
    async fn preview(&self, _rect: Option<crate::studio_host::PreviewRect>) -> Result<(), String> {
        Ok(())
    }
    async fn defaults(&self, _kind: String) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn focus(&self, pictures: Vec<Vec<u8>>, _w: u32, _h: u32) -> Result<Vec<Option<f32>>, String> {
        // The eye on the right, in every picture.
        self.focus_batches.lock().unwrap().push(pictures.len());
        Ok(vec![Some(0.8); pictures.len()])
    }

    /// The meters are read without the Studio's queue, as the real one's are.
    fn levels_now(&self, _names: &[String], _fast: bool) -> Option<Value> {
        Some(self.levels_json())
    }

    async fn act(&self, act: crate::studio_host::StudioAct) -> Result<Value, String> {
        // Each call the engine makes to the Studio's thread (tests count them per tick).
        *self.act_calls.lock().unwrap() += 1;
        self.fake_act(act).await
    }

    async fn settings(&self) -> crate::studio_host::StudioSettings {
        Default::default()
    }
    async fn set_settings(&self, _s: crate::studio_host::StudioSettings) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        let frames = {
            let mut f = self.frames.lock().unwrap();
            *f += 120;
            *f
        };
        let lagged = *self.lagged.lock().unwrap();
        let cycles = self.sidechain_cycles.lock().unwrap().clone();
        let mut out = json!({
            "disk_free_mb": 500_000.0,
            "replay": null,
            "engine": { "frames": frames, "lagged": lagged, "encoded": frames, "skipped": 0, "cpu": 20.0 },
            "stream": { "frames": frames, "dropped": 0, "reconnecting": false },
        });
        if !cycles.is_empty()
            && let Some(o) = out.as_object_mut()
        {
            o.insert("sidechain_cycles".into(), Value::Array(cycles));
        }
        Ok(out)
    }
    async fn record(&self, on: bool) -> Result<Value, String> {
        self.acts.lock().unwrap().push(format!("record {on}"));
        Ok(json!({}))
    }
    async fn record_pause(&self, _on: bool) -> Result<(), String> {
        Ok(())
    }
    async fn monitoring(&self) -> Result<Value, String> {
        Ok(json!({ "devices": [] }))
    }
    async fn stream_start(
        &self,
        _server: String,
        _key: String,
        _tracks: Vec<(u32, u32, u32)>,
    ) -> Result<Value, String> {
        if *self.stream_fails.lock().unwrap() {
            return Err("the server refused the key".into());
        }
        self.acts.lock().unwrap().push("stream true".into());
        *self.streaming.lock().unwrap() = true;
        Ok(json!({ "active": true }))
    }
    async fn stream_stop(&self) -> Result<(), String> {
        self.acts.lock().unwrap().push("stream false".into());
        *self.streaming.lock().unwrap() = false;
        Ok(())
    }
    async fn stream_stats(&self) -> Result<Value, String> {
        Ok(if *self.streaming.lock().unwrap() { json!({ "active": true }) } else { Value::Null })
    }
    async fn obs_collections(&self) -> Result<Value, String> {
        Ok(json!([]))
    }
    async fn import_obs(&self, _id: String) -> Result<Value, String> {
        Ok(json!({}))
    }
}

/// 19 Nov, live: the show's live scene was an empty "Main", and five minutes in the stream went
/// black; then, after the Studio was stopped and started, Go live said "a show is already
/// running". An empty scene is never switched to, and a show whose stream stopped is over.
#[tokio::test]
async fn a_show_never_goes_to_an_empty_scene_and_a_stopped_one_is_over() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Starting".into()),
        empty_scene: Mutex::new(Some("Live".into())),
        ..Default::default()
    });
    e.set_studio_host(studio.clone());
    e.set_test_ingest();
    e.patch_show_config(
        json!({
            "live_scene": "Live", "countdown_s": 0, "discord": false, "alerts_on": false, "bot_on": false,
            "start_stream": true,
        })
        .as_object()
        .unwrap(),
    )
    .await
    .unwrap();
    let run = e.start_show(true).await.unwrap();
    let live = run.steps.iter().find(|s| s.id == "live_scene").unwrap_or_else(|| panic!("{:?}", run.steps));
    assert_eq!(live.status, "skipped", "{live:?}");
    assert!(live.detail.contains("is empty"), "{live:?}");
    assert_eq!(*studio.current.lock().unwrap(), "Starting", "the scene on air stays");
    // The stream stops some other way (the Studio stopped): a new show may start.
    *studio.streaming.lock().unwrap() = false;
    assert!(e.start_show(true).await.is_ok(), "the old show was over");
}

/// M9-03: when `live_scene` isn't picked, the Show remembers whatever scene was on air when
/// Go live was pressed (never guessing a name), and the empty check looks inside groups and
/// hidden items.
#[tokio::test]
async fn show_picks_on_air_scene_and_checks_empty_deeply() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Desk Cam".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.patch_show_config(
        json!({
            "starting_scene": "Starting", "live_scene": null, "countdown_s": 10,
            "discord": false, "alerts_on": false, "bot_on": false,
        })
        .as_object()
        .unwrap(),
    )
    .await
    .unwrap();
    let run = e.start_show(true).await.unwrap();
    assert_eq!(run.phase, super::show::Phase::Countdown);
    assert_eq!(run.live_scene.as_deref(), Some("Desk Cam"), "captured the scene on air at Go live");
    assert_eq!(*studio.current.lock().unwrap(), "Starting");
    let live = e.skip_countdown().await.unwrap();
    assert_eq!(live.phase, super::show::Phase::Live);
    assert_eq!(*studio.current.lock().unwrap(), "Desk Cam", "returned to the on-air scene");
    e.end_show().await.unwrap();

    // Deep emptiness: a group with only hidden children is treated as empty and skipped.
    studio.scene_items.lock().unwrap().insert(
        "Live".into(),
        json!([{
            "id": 2, "name": "Group", "kind": "group", "group": true, "visible": true,
            "children": [{ "id": 3, "name": "Cam", "kind": "av_capture_input", "visible": false }]
        }]),
    );
    *studio.current.lock().unwrap() = "Starting".into();
    e.patch_show_config(json!({ "live_scene": "Live", "countdown_s": 0 }).as_object().unwrap()).await.unwrap();
    let run = e.start_show(true).await.unwrap();
    let step = run.steps.iter().find(|s| s.id == "live_scene").unwrap();
    assert_eq!(step.status, "skipped", "{step:?}");
    assert_eq!(*studio.current.lock().unwrap(), "Starting", "group of hidden items stays off air");
    e.end_show().await.unwrap();

    // A visible group with a visible child is non-empty and switches cleanly.
    studio.scene_items.lock().unwrap().insert(
        "Live".into(),
        json!([{
            "id": 2, "name": "Group", "kind": "group", "group": true, "visible": true,
            "children": [{ "id": 3, "name": "Cam", "kind": "av_capture_input", "visible": true }]
        }]),
    );
    let run = e.start_show(true).await.unwrap();
    let step = run.steps.iter().find(|s| s.id == "live_scene").unwrap();
    assert_eq!(step.status, "done", "{step:?}");
    assert_eq!(*studio.current.lock().unwrap(), "Live");
}

#[tokio::test]
async fn the_show_and_brb_run_in_the_studio_while_it_runs() {
    let (e, _d) = engine().await;
    let studio =
        Arc::new(FakeStudio { muted: Mutex::new(true), current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.patch_show_config(
        json!({
            "starting_scene": "Starting", "live_scene": "Live", "mic_sources": ["Mic"], "cam_sources": ["Camera"],
            "countdown_s": 0, "discord": false, "alerts_on": false, "bot_on": false,
        })
        .as_object()
        .unwrap(),
    )
    .await
    .unwrap();
    // No OBS anywhere: the pre-flight reads the Studio.
    let pf = e.preflight().await;
    let check = |id: &str| pf.checks.iter().find(|c| c.id == id).cloned().unwrap_or_else(|| panic!("{id}"));
    assert_eq!(check("obs").label, "Studio");
    assert!(check("live_scene").detail.contains("is in the Studio"), "{:?}", check("live_scene"));
    assert!(check("mic:Mic").detail.contains("Muted in the Studio"), "{:?}", check("mic:Mic"));
    assert!(check("cam:Camera").detail.contains("Hidden"), "{:?}", check("cam:Camera"));
    // Its fixes act in the Studio.
    e.preflight_fix("unmute:Mic").await.unwrap();
    e.preflight_fix("show:Live/Camera").await.unwrap();
    assert!(!*studio.muted.lock().unwrap());
    // Start: the starting scene, then the live one (no countdown).
    let run = e.start_show(true).await.unwrap();
    let step = |id: &str| run.steps.iter().find(|s| s.id == id).map(|s| (s.status.clone(), s.detail.clone()));
    assert_eq!(step("starting_scene").map(|s| s.0), Some("done".into()));
    assert_eq!(step("live_scene"), Some(("done".into(), "The Studio is on \"Live\".".into())));
    // BRB: there and back, the mic muted meanwhile.
    e.patch_scenes_config(json!({ "brb_scene": "BRB", "brb_mute": ["Mic"] }).as_object().unwrap()).await.unwrap();
    e.set_brb(true).await.unwrap();
    assert_eq!(*studio.current.lock().unwrap(), "BRB");
    e.set_brb(false).await.unwrap();
    assert_eq!(*studio.current.lock().unwrap(), "Live", "back where we were");
    assert_eq!(
        studio.acts.lock().unwrap().clone(),
        [
            "mute Mic false",
            "edit Live 7 Show",
            "scene Starting",
            "scene Live",
            "scene BRB",
            "mute Mic true",
            "scene Live",
            "mute Mic false",
        ]
    );
}

#[tokio::test]
async fn a_raid_puts_its_rules_scene_on_for_a_while_and_a_follow_shows_a_source() {
    let (e, _d) = engine().await;
    let obs = with_obs(&e).await;
    let rules = json!([
        { "when": "raid", "min": 5, "scene": "BRB", "seconds": 1 },
        { "when": "follow", "source": "Webcam", "seconds": 1 },
    ]);
    let mut patch = serde_json::Map::new();
    patch.insert("event_rules".into(), rules);
    e.patch_scenes_config(&patch).await.unwrap();
    let raid = |viewers: u32| {
        Event::live(
            Platform::Twitch,
            Some(format!("raid-{viewers}")),
            Millis(0),
            EventKind::Raid { from: Actor::named(Platform::Twitch, "pal"), viewers },
        )
    };
    let current = || obs.lock().unwrap().current.clone();
    // Under the rule's minimum: nothing.
    e.rules_saw(&raid(3)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(current(), "Starting Soon");
    // At it: the rule's scene, then back after its second.
    e.rules_saw(&raid(8)).await;
    eventually(|| current() == "BRB").await;
    eventually(|| current() == "Starting Soon").await;

    // A follow shows the hidden Webcam in the scene on air for its second.
    {
        let mut o = obs.lock().unwrap();
        o.current = "Gameplay".into();
        let cam =
            o.scenes.iter_mut().find(|s| s.name == "Gameplay").unwrap().items.iter_mut().find(|i| i.source == "Webcam");
        cam.unwrap().enabled = false;
    }
    let shown = || {
        let o = obs.lock().unwrap();
        o.scenes
            .iter()
            .find(|s| s.name == "Gameplay")
            .unwrap()
            .items
            .iter()
            .find(|i| i.source == "Webcam")
            .unwrap()
            .enabled
    };
    let follow = Event::live(
        Platform::Twitch,
        Some("follow-1".into()),
        Millis(0),
        EventKind::Follow { actor: Actor::named(Platform::Twitch, "newfan") },
    );
    e.rules_saw(&follow).await;
    eventually(shown).await;
    eventually(|| !shown()).await;
}

/// The pre-flight checks what the Studio actually hears and shows: a mic that's on but silent,
/// a camera that's shown but black.
#[tokio::test]
async fn the_preflight_hears_a_silent_mic_and_sees_a_black_camera() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Live".into()),
        cam_shown: Mutex::new(true),
        mic_db: Mutex::new(-90.0),
        cam_black: Mutex::new(true),
        ..Default::default()
    });
    e.set_studio_host(studio.clone());
    e.patch_show_config(
        json!({ "live_scene": "Live", "mic_sources": ["Mic"], "cam_sources": ["Camera"] }).as_object().unwrap(),
    )
    .await
    .unwrap();
    let pf = e.preflight().await;
    let check = |pf: &crate::studio::show::Preflight, id: &str| pf.checks.iter().find(|c| c.id == id).cloned().unwrap();
    let mic = check(&pf, "mic:Mic");
    assert_eq!(mic.status, ferrocast_core::show::CheckStatus::Warn);
    assert!(mic.detail.contains("silent"), "{mic:?}");
    let cam = check(&pf, "cam:Camera");
    assert_eq!(cam.status, ferrocast_core::show::CheckStatus::Fail);
    assert!(cam.detail.contains("black"), "{cam:?}");
    assert!(!pf.ready);
    // Sound in, a picture on: both fine.
    *studio.mic_db.lock().unwrap() = -18.0;
    *studio.cam_black.lock().unwrap() = false;
    let pf = e.preflight().await;
    assert_eq!(check(&pf, "mic:Mic").status, ferrocast_core::show::CheckStatus::Ok);
    assert_eq!(check(&pf, "cam:Camera").status, ferrocast_core::show::CheckStatus::Ok);
}

/// A watched camera black long enough puts the show on BRB by itself, and its picture coming
/// back returns it to where it was.
#[tokio::test]
async fn a_black_camera_puts_the_show_on_brb_and_back() {
    use ferrocast_core::show::LiveAlert;
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.patch_scenes_config(json!({ "brb_scene": "BRB", "brb_when_black": true }).as_object().unwrap()).await.unwrap();
    let alert = |cleared| LiveAlert {
        id: "camera:Cam:black".into(),
        level: "error",
        message: String::new(),
        detail: None,
        cleared,
        source: None,
        action: None,
        dismiss: None,
    };
    e.brb_when_black(&[alert(false)]).await;
    assert_eq!(*studio.current.lock().unwrap(), "BRB");
    // Another alert while black changes nothing; the picture back returns.
    e.brb_when_black(&[]).await;
    assert_eq!(*studio.current.lock().unwrap(), "BRB");
    e.brb_when_black(&[alert(true)]).await;
    assert_eq!(*studio.current.lock().unwrap(), "Live");
    // Asked for without a BRB scene: refused.
    assert!(e.patch_scenes_config(json!({ "brb_scene": null }).as_object().unwrap()).await.is_err());
}

/// M9-10: manual BRB holds survive automatic releases (ad break, black camera) and hotkeys
/// route through the locked broadcast state machine.
#[tokio::test]
async fn brb_holds_isolate_manual_from_auto_and_hotkeys_run_the_show() {
    use ferrocast_core::show::LiveAlert;
    let (e, _d) = engine().await;
    e.start_golive(0).await;
    let studio =
        Arc::new(FakeStudio { current: Mutex::new("Live".into()), cam_shown: Mutex::new(true), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.patch_scenes_config(json!({ "brb_scene": "BRB", "brb_when_black": true }).as_object().unwrap()).await.unwrap();

    // Streamer manually turns BRB on; a camera goes black and comes back — manual BRB stays!
    e.set_brb(true).await.unwrap();
    assert_eq!(*studio.current.lock().unwrap(), "BRB");
    let alert = |cleared| LiveAlert {
        id: "camera:Cam:black".into(),
        level: "error",
        message: String::new(),
        detail: None,
        cleared,
        source: None,
        action: None,
        dismiss: None,
    };
    e.brb_when_black(&[alert(false)]).await;
    e.brb_when_black(&[alert(true)]).await;
    assert_eq!(*studio.current.lock().unwrap(), "BRB", "black-cam clear must not cancel manual BRB");
    // Manual Back returns cleanly to "Live".
    e.set_brb(false).await.unwrap();
    assert_eq!(*studio.current.lock().unwrap(), "Live");

    // Hotkey go_live with a Show style runs the Show (starting scene + stream + countdown)
    // without mutating saved ShowConfig.start_stream.
    e.patch_show_config(
        json!({
            "starting_scene": "Starting", "live_scene": "Live", "countdown_s": 10,
            "start_stream": false, "stop_stream": false, "stop_delay_s": 0,
            "discord": false, "alerts_on": false, "bot_on": false, "recap_message": null,
        })
        .as_object()
        .unwrap(),
    )
    .await
    .unwrap();
    e.go_live().await.unwrap();
    assert!(!e.show_config().start_stream, "saved ShowConfig was not silently rewritten");
    assert_eq!(e.show_run().unwrap().phase, super::show::Phase::Countdown);
    assert_eq!(*studio.current.lock().unwrap(), "Starting");
    assert!(*studio.streaming.lock().unwrap(), "go_live started streaming");
    // Pressing go_live during the countdown advances to Live without conflict.
    e.go_live().await.unwrap();
    assert_eq!(e.show_run().unwrap().phase, super::show::Phase::Live);
    assert_eq!(*studio.current.lock().unwrap(), "Live");
    // Pressing end_live ends the Show and stops the stream.
    e.end_live().await.unwrap();
    assert_eq!(e.show_run().unwrap().phase, super::show::Phase::Ended);
    assert!(!*studio.streaming.lock().unwrap());

    // Plain "Just go live" style: go_live streams directly without starting a Show.
    e.patch_show_config(
        json!({
            "starting_scene": null, "ending_scene": null, "countdown_s": 0,
            "discord": false, "preset_id": null, "replay_buffer": false,
        })
        .as_object()
        .unwrap(),
    )
    .await
    .unwrap();
    let prev_id = e.show_run().unwrap().id;
    e.go_live().await.unwrap();
    assert!(*studio.streaming.lock().unwrap());
    assert_eq!(e.show_run().unwrap().id, prev_id, "plain go_live did not start a Show");
    e.end_live().await.unwrap();
    assert!(!*studio.streaming.lock().unwrap());
}

/// M7-01: a recording that stops by itself (a full disk, a drive taken away) is said once on the
/// dashboard in one line with its detail, however many times the watch looks; low room is said
/// once before it runs out.
#[tokio::test]
async fn a_recording_that_stops_is_said_once_and_low_room_before_it() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio::default());
    e.set_studio_host(studio.clone());
    let mut live = e.subscribe_live();
    let notices = |live: &mut tokio::sync::broadcast::Receiver<crate::frames::LiveFrame>| {
        let mut out = Vec::new();
        while let Ok(f) = live.try_recv() {
            let v: serde_json::Value = serde_json::from_str(&f.text).unwrap();
            if v["type"] == "notice" {
                out.push(v["data"].clone());
            }
        }
        out
    };
    // Room running low while it runs: one warning, not one per look.
    *studio.record_now.lock().unwrap() = json!({ "file": "/r/a.mp4", "active": true, "error": null,
        "bytes": 600_000_000u64, "seconds": 60, "disk_free_mb": 1500 });
    for _ in 0..10 {
        e.record_watch_tick().await;
    }
    let n = notices(&mut live);
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!((n[0]["key"].as_str(), n[0]["level"].as_str()), (Some("record-space"), Some("warn")));
    assert!(n[0]["detail"].as_str().unwrap().contains("recording stops and keeps what it has"), "{n:?}");
    // The disk fills: it stopped, with the reason. One notice over many looks.
    *studio.record_now.lock().unwrap() = json!({ "file": "/r/a.mp4", "active": false,
        "error": "The recording stopped: the disk is full.", "bytes": 1_500_000_000u64, "seconds": 90,
        "disk_free_mb": 0, "error_detail": "Free some space or choose another drive, then record again." });
    for _ in 0..30 {
        e.record_watch_tick().await;
    }
    let n = notices(&mut live);
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!((n[0]["key"].as_str(), n[0]["level"].as_str()), (Some("record-stopped"), Some("error")));
    assert_eq!(n[0]["message"], "Recording stopped: the disk is full");
    assert!(n[0]["detail"].as_str().unwrap().contains("Free some space"), "{n:?}");
}

/// A broken sidechain cycle reported by Studio stats is broadcast to the dashboard once with a
/// concise line and `(i)` detail, stays silent on repeated polls, and forgets once cleared.
#[tokio::test]
async fn a_sidechain_cycle_is_noticed_once_through_studio_stats() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio::default());
    e.set_studio_host(studio.clone());
    let mut live = e.subscribe_live();
    let notices = |live: &mut tokio::sync::broadcast::Receiver<crate::frames::LiveFrame>| {
        let mut out = Vec::new();
        while let Ok(f) = live.try_recv() {
            let v: serde_json::Value = serde_json::from_str(&f.text).unwrap();
            if v["type"] == "notice" {
                out.push(v["data"].clone());
            }
        }
        out
    };

    *studio.sidechain_cycles.lock().unwrap() = vec![json!({ "source": "Voice", "key": "Music" })];
    for _ in 0..20 {
        let _ = e.studio_stats().await.unwrap();
    }
    let n = notices(&mut live);
    assert_eq!(n.len(), 1, "sidechain loop reported once across 20 polls: {n:?}");
    assert_eq!((n[0]["key"].as_str(), n[0]["level"].as_str()), (Some("sidechain-cycle"), Some("warn")));
    assert_eq!(n[0]["message"], "Sidechain loop between Voice and Music was broken");
    assert!(n[0]["detail"].as_str().unwrap().contains("silence"), "{n:?}");

    // Clearing the loop lets a future recurrence notify once again.
    studio.sidechain_cycles.lock().unwrap().clear();
    let _ = e.studio_stats().await.unwrap();
    assert!(notices(&mut live).is_empty());

    *studio.sidechain_cycles.lock().unwrap() = vec![json!({ "source": "Voice", "key": "Music" })];
    let _ = e.studio_stats().await.unwrap();
    assert_eq!(notices(&mut live).len(), 1);
}

/// 19 Nov: a muted mic, a quiet one and a scene with only a mic went unnoticed because the watch
/// looked only at the Show's own mic list. Every mic on air is read now, the Show's list empty.
#[tokio::test]
async fn the_live_watch_reads_every_mic_on_air_and_the_scene_picture() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Live".into()),
        muted: Mutex::new(true),
        mic_db: Mutex::new(-100.0),
        mic_input: Mutex::new(Some(-22.0)),
        cam_shown: Mutex::new(true),
        ..Default::default()
    });
    e.set_studio_host(studio.clone());
    assert!(e.show_config().mic_sources.is_empty());
    let sample = e.watch_sample(0, &e.show_config()).await;
    // The mic is found (the desktop sound is not a mic), muted, hearing speech.
    assert_eq!(sample.levels.len(), 1, "{:?}", sample.levels);
    let m = &sample.levels[0];
    assert!(m.name == "Mic" && m.muted && m.input_db == -22.0 && m.peak_db == -100.0, "{m:?}");
    // "Live" has a camera shown; a scene with only a mic is "empty".
    assert_eq!(sample.scene.as_ref().map(|s| s.empty), Some(false));
    studio
        .scene_items
        .lock()
        .unwrap()
        .insert("Live".into(), json!([{ "id": 1, "name": "Mic", "kind": "coreaudio_input_capture", "visible": true }]));
    let sample = e.watch_sample(2000, &e.show_config()).await;
    assert_eq!(sample.scene.as_ref().map(|s| s.empty), Some(true), "a mic alone is no picture");
    // Speaking into it twice: one notice, naming the mic, with its one-tap fix.
    let first = e.live_watch_tick().await;
    assert!(first.iter().all(|a| a.id != "mic:muted:Mic"), "not on the first look: {first:?}");
    let second = e.live_watch_tick().await;
    let a = second.iter().find(|a| a.id == "mic:muted:Mic").unwrap_or_else(|| panic!("{second:?}"));
    assert_eq!((a.action, a.source.as_deref()), (Some("unmute"), Some("Mic")));
    assert!(e.live_watch_tick().await.iter().all(|a| a.id != "mic:muted:Mic"), "said once");
}

/// Before Go live: an on-air scene with only a mic, and a muted mic that isn't on the Show's list,
/// are warned about (never blocked).
#[tokio::test]
async fn preflight_warns_about_a_black_scene_and_a_muted_mic() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Live".into()),
        muted: Mutex::new(true),
        mic_db: Mutex::new(-100.0),
        ..Default::default()
    });
    studio
        .scene_items
        .lock()
        .unwrap()
        .insert("Live".into(), json!([{ "id": 1, "name": "Mic", "kind": "coreaudio_input_capture", "visible": true }]));
    e.set_studio_host(studio.clone());
    let p = e.preflight().await;
    let c = |id: &str| p.checks.iter().find(|c| c.id == id);
    let pic = c("picture:Live").unwrap_or_else(|| panic!("{:?}", p.checks));
    assert_eq!(pic.status, ferrocast_core::show::CheckStatus::Warn);
    let mic = c("mic:Mic").unwrap_or_else(|| panic!("{:?}", p.checks));
    assert_eq!(mic.fix.as_ref().map(|f| f.href.as_str()), Some("action:unmute:Mic"));
    assert!(p.ready, "warnings never stop Go live");
    // A camera in the scene and the mic on: both lines go.
    *studio.muted.lock().unwrap() = false;
    *studio.mic_db.lock().unwrap() = -30.0;
    studio.scene_items.lock().unwrap().clear();
    *studio.cam_shown.lock().unwrap() = true;
    let p = e.preflight().await;
    assert!(p.checks.iter().all(|c| c.id != "picture:Live" && c.id != "mic:Mic"), "{:?}", p.checks);
}

fn countdown_cfg() -> serde_json::Value {
    json!({ "countdown_s": 30, "discord": false, "alerts_on": false, "bot_on": false })
}

/// 19 Nov, path 1: the stream wouldn't start but the show sat in Countdown, so the next Go live
/// said "A show is already running". A show whose stream can't start never begins.
#[tokio::test]
async fn a_failed_stream_start_never_leaves_a_countdown_behind() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Live".into()),
        stream_fails: Mutex::new(true),
        ..Default::default()
    });
    e.set_studio_host(studio.clone());
    e.set_test_ingest();
    e.patch_show_config(countdown_cfg().as_object().unwrap()).await.unwrap();
    let opts = || crate::studio::show::ShowStartOpts { force: true, stream: Some(true) };
    for _ in 0..2 {
        let err = e.start_show_with(opts()).await.expect_err("the stream can't start");
        assert!(!err.to_string().contains("already running"), "{err}");
        assert!(err.to_string().contains("refused"), "says why: {err}");
        assert!(!e.is_show_active(), "no show is left running");
    }
    // The key works again: Go live starts cleanly.
    *studio.stream_fails.lock().unwrap() = false;
    assert!(e.start_show_with(opts()).await.is_ok());
}

/// Paths 2 and 4: the stream stopped (or the Studio went away) during the countdown; Go live
/// again must start a new show, not say one is running.
#[tokio::test]
async fn a_stream_stopped_in_the_countdown_ends_that_show() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.set_test_ingest();
    e.patch_show_config(countdown_cfg().as_object().unwrap()).await.unwrap();
    let opts = || crate::studio::show::ShowStartOpts { force: true, stream: Some(true) };
    e.start_show_with(opts()).await.unwrap();
    assert!(e.is_show_active());
    e.studio_stream_stop(false).await.unwrap();
    assert!(!e.is_show_active(), "the countdown went with the stream");
    assert!(e.start_show_with(opts()).await.is_ok(), "Go live again works");
    // Same, when the stream stopped behind our back (the rig says it's off).
    *studio.streaming.lock().unwrap() = false;
    assert!(e.start_show_with(opts()).await.is_ok(), "a countdown with no stream is stale");
}

/// Path 3: a show started without the stream (Show tab) and then Go live from the desk.
#[tokio::test]
async fn go_live_from_a_show_that_runs_without_the_stream_starts_the_stream() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.set_test_ingest();
    e.patch_show_config(
        json!({ "discord": false, "alerts_on": false, "bot_on": false, "start_stream": false }).as_object().unwrap(),
    )
    .await
    .unwrap();
    e.start_show_with(crate::studio::show::ShowStartOpts { force: true, stream: Some(false) }).await.unwrap();
    assert!(!*studio.streaming.lock().unwrap());
    let r = e.start_show_with(crate::studio::show::ShowStartOpts { force: true, stream: Some(true) }).await;
    assert!(r.is_ok(), "{r:?}");
    assert!(*studio.streaming.lock().unwrap(), "the stream is on");
}

/// Path 5: the Studio crashed (it isn't running any more) and is then stopped: the show still ends.
#[tokio::test]
async fn stopping_the_studio_ends_a_show_even_when_it_had_already_gone() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.set_test_ingest();
    e.patch_show_config(countdown_cfg().as_object().unwrap()).await.unwrap();
    e.start_show_with(crate::studio::show::ShowStartOpts { force: true, stream: Some(true) }).await.unwrap();
    assert!(e.is_show_active());
    *studio.studio_down.lock().unwrap() = true;
    e.studio_stop().await.unwrap();
    assert!(!e.is_show_active(), "a show with no Studio under it is over");
}

/// REV21 R2.6 (1): a show running on OBS while the Studio is off is not the Studio's: turning
/// the (already off) Studio off must leave it. (The stale-show clearing of 1c4b9bb is for a show
/// that had the Studio under it.)
#[tokio::test]
async fn stopping_a_studio_that_is_off_leaves_a_show_running_on_obs() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    *studio.studio_down.lock().unwrap() = true;
    e.set_studio_host(studio.clone());
    let _obs = with_obs(&e).await;
    e.set_test_ingest();
    e.patch_show_config(countdown_cfg().as_object().unwrap()).await.unwrap();
    e.start_show_with(crate::studio::show::ShowStartOpts { force: true, stream: Some(false) }).await.unwrap();
    assert!(e.is_show_active(), "a show runs on OBS");
    e.studio_stop().await.unwrap();
    assert!(e.is_show_active(), "the Studio was never under it");
}

/// REV21 R2.6 (2): the stream-stopped check and the cancel were two separate looks at the
/// machine; a show that had gone Live (or begun again) in between was wiped. The cancel is
/// conditional under one lock now.
#[tokio::test]
async fn a_stream_stop_never_ends_a_show_that_is_no_longer_counting_down() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.set_test_ingest();
    e.patch_show_config(countdown_cfg().as_object().unwrap()).await.unwrap();
    e.start_show_with(crate::studio::show::ShowStartOpts { force: true, stream: Some(true) }).await.unwrap();
    assert!(e.is_show_active());
    // The show reaches Live between the stop's look and its cancel: the cancel must see that.
    {
        let mut m = e.studio().machine.lock().unwrap_or_else(|p| p.into_inner());
        m.phase = crate::studio::show::BroadcastPhase::Live;
    }
    e.end_show_whose_stream_stopped();
    assert!(e.is_show_active(), "a live show stays (its own ending, or the next Go live, takes it)");
    // And a countdown is still ended by it.
    {
        let mut m = e.studio().machine.lock().unwrap_or_else(|p| p.into_inner());
        m.phase = crate::studio::show::BroadcastPhase::Countdown;
    }
    e.end_show_whose_stream_stopped();
    assert!(!e.is_show_active());
}

/// REV21 R2.6 (3): a show whose stream is started by "at zero" (not by Start show) must count as
/// having streamed: when that stream later stops, the next Start show must not be refused with
/// "A show is already running".
#[tokio::test]
async fn a_stream_started_at_zero_makes_the_show_stale_when_it_stops() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.set_test_ingest();
    e.patch_show_config(
        json!({ "countdown_s": 30, "discord": false, "alerts_on": false, "bot_on": false, "start_stream": false,
                "at_zero": { "start_stream": true, "switch": false, "marker": false } })
        .as_object()
        .unwrap(),
    )
    .await
    .unwrap();
    let no_stream = || crate::studio::show::ShowStartOpts { force: true, stream: Some(false) };
    e.start_show_with(no_stream()).await.unwrap();
    e.go_live_now_for_test().await.unwrap();
    assert!(*studio.streaming.lock().unwrap(), "the stream started at zero");
    // The stream drops by itself.
    *studio.streaming.lock().unwrap() = false;
    let again = e.start_show_with(no_stream()).await;
    assert!(again.is_ok(), "the next show starts: {again:?}");
}

/// REV21 / S61a #4: a wake (or a new stream) starts the watch over; a BRB that a black camera
/// put on by itself must come off with it, and the page be told what was dropped.
#[tokio::test]
async fn a_reset_with_a_black_camera_raised_takes_brb_off_and_tells_the_page() {
    use ferrocast_core::show::{LiveWatchConfig, WatchSample};
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio { current: Mutex::new("Live".into()), ..Default::default() });
    e.set_studio_host(studio.clone());
    e.patch_scenes_config(json!({ "brb_scene": "BRB", "brb_when_black": true }).as_object().unwrap()).await.unwrap();
    // The camera black for longer than its limit: raised, and BRB goes on by itself.
    let cfg = LiveWatchConfig::default();
    let sample = |at| WatchSample { at, cameras: vec![("Camera".into(), true, 1)], ..Default::default() };
    let mut alerts = Vec::new();
    for at in [0, 12_000] {
        alerts.extend(e.studio().live_watch.lock().unwrap().tick(&cfg, &sample(at)));
    }
    assert!(alerts.iter().any(|a| a.id == "camera:Camera:black" && !a.cleared), "raised: {alerts:?}");
    e.brb_when_black(&alerts).await;
    assert_eq!(*studio.current.lock().unwrap(), "BRB");
    // A wake: everything starts over.
    let told = e.reset_live_watch().await;
    assert!(told.iter().any(|a| a.id == "camera:Camera:black" && a.cleared), "the page is told: {told:?}");
    assert_eq!(*studio.current.lock().unwrap(), "Live", "BRB never stays stuck");
    assert!(e.live_alerts().is_empty());
    // Nothing more to tell, and no BRB to take off a second time.
    assert!(e.reset_live_watch().await.is_empty());
}

/// REV21 R2.3, S61a #2: a muted mic that isn't the voice (another mic carries it) is no
/// warning before Go live; with no other mic it still is.
#[tokio::test]
async fn preflight_does_not_warn_about_a_muted_mic_while_another_carries_the_voice() {
    let (e, _d) = engine().await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Live".into()),
        cam_shown: Mutex::new(true),
        muted: Mutex::new(true),
        mic_db: Mutex::new(-100.0),
        mic_input: Mutex::new(Some(-30.0)),
        two_mics: Mutex::new(true),
        ..Default::default()
    });
    e.set_studio_host(studio.clone());
    let mut checks = Vec::new();
    e.preflight_picture_and_mics(&crate::studio::rig::Rig::Studio, &e.show_config(), Some("Live"), &mut checks).await;
    assert!(checks.iter().all(|c| !c.id.starts_with("mic:")), "{checks:?}");
    *studio.two_mics.lock().unwrap() = false;
    let mut checks = Vec::new();
    e.preflight_picture_and_mics(&crate::studio::rig::Rig::Studio, &e.show_config(), Some("Live"), &mut checks).await;
    assert!(checks.iter().any(|c| c.id == "mic:Mic"), "alone it is warned about: {checks:?}");
}

/// REV21 R2.7: a live tick used to make a handful of separate reads on the Studio's thread
/// (Scenes twice, Audio, Items per scene, Look); it makes two now: one snapshot (scenes, the
/// on-air scene's sounds, the items to judge it) and the cameras' look.
#[tokio::test]
async fn a_live_tick_asks_the_studios_thread_at_most_twice() {
    let (e, _d) = engine().await;
    go_live(&e).await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Live".into()),
        cam_shown: Mutex::new(true),
        two_mics: Mutex::new(true),
        ..Default::default()
    });
    e.set_studio_host(studio.clone());
    e.patch_show_config(json!({ "cam_sources": ["Camera"] }).as_object().unwrap()).await.unwrap();
    // The pieces the loop runs on one snapshot.
    let calls = || *studio.act_calls.lock().unwrap();
    let snap = e.watch_snapshot().await;
    e.scene_chapter_tick_with(snap.scenes.as_ref()).await;
    let alerts = e.live_watch_tick_with(&snap).await;
    assert_eq!(calls(), 2, "the snapshot and the cameras' look; alerts: {alerts:?}");
    // And what the snapshot carries is what the separate reads gave: the scene is judged, the mics found.
    let sample = e.watch_sample_with(0, &e.show_config(), &snap).await;
    assert_eq!(sample.scene.as_ref().map(|s| (s.name.as_str(), s.empty)), Some(("Live", false)));
    assert_eq!(sample.levels.len(), 2, "{:?}", sample.levels);
    assert_eq!(sample.cameras.len(), 1);
}

/// The same through the loop itself: its first look at a streaming Studio makes two acts.
#[tokio::test]
async fn the_watch_loop_makes_two_acts_in_a_look() {
    let (e, _d) = engine().await;
    go_live(&e).await;
    let studio = Arc::new(FakeStudio {
        current: Mutex::new("Live".into()),
        cam_shown: Mutex::new(true),
        streaming: Mutex::new(true),
        ..Default::default()
    });
    e.set_studio_host(studio.clone());
    e.patch_show_config(json!({ "cam_sources": ["Camera"] }).as_object().unwrap()).await.unwrap();
    e.watch_live();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(*studio.act_calls.lock().unwrap(), 2, "one look = a snapshot and the cameras");
}
