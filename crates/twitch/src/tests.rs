//! Tests against a fake Twitch (ID server, Helix and an EventSub WebSocket the test drives).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrocast_core::event::{ChatMode, ConnectorStatus, EventKind, Fragment, Roles};
use ferrocast_core::moderation::ModeChange;
use ferrocast_testkit::twitch::{notification, push};
use serde_json::json;
use tokio::sync::mpsc;

use super::*;

async fn fake() -> (ferrocast_testkit::twitch::St, Endpoints) {
    let (st, (id, api, eventsub)) = ferrocast_testkit::twitch::fake().await;
    (st, Endpoints { ingest: id.clone(), id, api, eventsub })
}
use crate::auth::{Poll, Tokens};
use crate::helix::Helix;

fn auth_for(ep: &Endpoints, saved: Arc<Mutex<Vec<Tokens>>>) -> Arc<Auth> {
    let tokens = Tokens {
        access_token: "access-0".into(),
        refresh_token: "refresh-0".into(),
        expires_at: now_ms() + 3_600_000,
        scopes: vec![],
    };
    Arc::new(Auth::new(
        http_client(),
        ep.clone(),
        "client".into(),
        tokens,
        Arc::new(move |t: &Tokens| {
            saved.lock().unwrap().push(t.clone());
            Ok(())
        }),
    ))
}

async fn next_event(rx: &mut mpsc::Receiver<ferrocast_core::event::Event>) -> ferrocast_core::event::Event {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out").expect("closed")
}

async fn wait_for(mut f: impl FnMut() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened");
}

#[tokio::test]
async fn device_code_sign_in() {
    let (_st, ep) = fake().await;
    let http = http_client();
    let code = auth::start(&http, &ep, "client").await.unwrap();
    assert_eq!(code.user_code, "ABCD-EFGH");
    assert_eq!(auth::poll(&http, &ep, "client", &code.device_code).await.unwrap(), Poll::Pending);
    let Poll::Done(t) = auth::poll(&http, &ep, "client", &code.device_code).await.unwrap() else { panic!("not done") };
    assert_eq!(t.access_token, "access-0");
    assert!(t.missing_scopes().is_empty());
    assert!(!t.needs_refresh(now_ms()));
}

#[tokio::test]
async fn a_401_refreshes_once_saves_the_new_tokens_and_retries() {
    let (st, ep) = fake().await;
    st.lock().unwrap().fail_next_with_401 = true;
    let saved = Arc::new(Mutex::new(Vec::new()));
    let helix = Helix::new(auth_for(&ep, saved.clone()));
    let me = helix.me().await.unwrap();
    assert_eq!(me.id, "111");
    assert_eq!(st.lock().unwrap().refreshes, 1);
    assert_eq!(saved.lock().unwrap()[0].refresh_token, "refresh-1", "the new single-use refresh token was saved");
}

#[tokio::test]
async fn a_revoked_refresh_token_means_sign_in_again() {
    let (_st, ep) = fake().await;
    let http = http_client();
    assert_eq!(auth::refresh(&http, &ep, "client", "revoked").await.unwrap_err(), TwitchError::SignInNeeded);
}

#[tokio::test]
async fn chat_that_twitch_drops_is_reported_not_silently_lost() {
    let (st, ep) = fake().await;
    let helix = Helix::new(auth_for(&ep, Arc::default()));
    helix.send_chat("111", "111", "hello", Some("parent")).await.unwrap();
    assert_eq!(st.lock().unwrap().chats[0]["reply_parent_message_id"], "parent");
    let err = helix.send_chat("111", "111", "automod bait", None).await.unwrap_err();
    assert!(err.to_string().contains("AutoMod"), "{err}");
}

#[tokio::test]
async fn shoutouts_find_the_last_game_someone_streamed() {
    let (_st, ep) = fake().await;
    let c = connector::TwitchConnector { helix: Helix::new(auth_for(&ep, Arc::default())), user_id: "111".into() };
    use ferrocast_connector::Connector;
    assert_eq!(c.last_game("@Friend").await.unwrap().as_deref(), Some("Hades II"));
    assert_eq!(c.last_game("quiet").await.unwrap(), None, "no game set");
    assert_eq!(c.last_game("nobody").await.unwrap(), None, "no such channel");
    assert_eq!(c.last_game("bad login!").await.unwrap(), None, "never sent to Twitch");
}

#[tokio::test]
async fn eventsub_subscribes_maps_events_and_survives_a_handover() {
    let (st, ep) = fake().await;
    let helix = Helix::new(auth_for(&ep, Arc::default()));
    let (sink, mut rx) = mpsc::channel(64);
    tokio::spawn(eventsub::run(helix, "111".into(), ep.eventsub.clone(), sink));

    let first = next_event(&mut rx).await;
    assert!(
        matches!(&first.kind, EventKind::Connector(ConnectorStatus::ScopesMissing { scopes }) if scopes == &["channel.ad_break.begin"])
    );
    let connected = next_event(&mut rx).await;
    assert!(matches!(connected.kind, EventKind::Connector(ConnectorStatus::Connected)));
    let created = st.lock().unwrap().subs.len();
    assert_eq!(created, map::SUBSCRIPTIONS.len() - 1);
    assert!(st.lock().unwrap().subs.iter().all(|(s, _)| s == "session-1"));

    push(
        &st,
        "session-1",
        notification(
            "channel.follow",
            "n-1",
            json!({
        "user_id": "9", "user_login": "fan", "user_name": "Fan", "broadcaster_user_id": "111" }),
        ),
    );
    let follow = next_event(&mut rx).await;
    assert!(matches!(&follow.kind, EventKind::Follow { actor } if actor.display_name == "Fan"));
    assert_eq!(follow.source_id.as_deref(), Some("n-1"));

    // Twitch moves us. Subscriptions must carry over (no new ones), and an event sent to the
    // old socket during the switch still arrives.
    let base = st.lock().unwrap().base.replace("http", "ws");
    push(
        &st,
        "session-1",
        json!({ "metadata": { "message_type": "session_reconnect" },
                                   "payload": { "session": { "reconnect_url": format!("{base}/ws") } } }),
    );
    push(
        &st,
        "session-1",
        notification("channel.follow", "n-2", json!({ "user_id": "8", "user_login": "late", "user_name": "Late" })),
    );
    let during = next_event(&mut rx).await;
    assert_eq!(during.source_id.as_deref(), Some("n-2"));
    wait_for(|| st.lock().unwrap().sessions == 2).await;
    push(
        &st,
        "session-2",
        notification(
            "channel.raid",
            "n-3",
            json!({
        "from_broadcaster_user_id": "5", "from_broadcaster_user_login": "pal", "from_broadcaster_user_name": "Pal", "viewers": 42 }),
        ),
    );
    let raid = next_event(&mut rx).await;
    assert!(matches!(raid.kind, EventKind::Raid { viewers: 42, .. }));
    assert_eq!(st.lock().unwrap().subs.len(), created, "no re-subscription after a handover");
}

#[tokio::test]
async fn a_silent_socket_is_detected_and_replaced() {
    let (st, ep) = fake().await;
    st.lock().unwrap().keepalive = 1;
    let helix = Helix::new(auth_for(&ep, Arc::default()));
    let (sink, mut rx) = mpsc::channel(64);
    tokio::spawn(eventsub::run(helix, "111".into(), ep.eventsub.clone(), sink));
    let mut saw_reconnecting = false;
    for _ in 0..6 {
        if let EventKind::Connector(ConnectorStatus::Reconnecting { .. }) = next_event(&mut rx).await.kind {
            saw_reconnecting = true;
            break;
        }
    }
    assert!(saw_reconnecting, "the watchdog noticed the dead socket");
    wait_for(|| st.lock().unwrap().sessions >= 2).await;
}

#[test]
fn chat_mapping_with_emotes_badges_replies_and_shared_chat() {
    let ev = json!({
        "broadcaster_user_id": "111", "chatter_user_id": "42", "chatter_user_login": "pix", "chatter_user_name": "Pix",
        "message_id": "abc", "color": "#FF0000",
        "message": { "text": "hi Kappa @streamer", "fragments": [
            { "type": "text", "text": "hi " },
            { "type": "emote", "text": "Kappa", "emote": { "id": "25", "format": ["static"] } },
            { "type": "text", "text": " " },
            { "type": "mention", "text": "@streamer", "mention": { "user_login": "streamer" } } ] },
        "badges": [{ "set_id": "moderator", "id": "1", "info": "" }, { "set_id": "subscriber", "id": "12", "info": "12" }],
        "reply": { "parent_message_id": "parent-1" },
        "source_broadcaster_user_id": "777", "source_broadcaster_user_name": "Partner"
    });
    let e = map::map("channel.chat.message", "delivery-1", &ev, ferrocast_core::event::Millis(1));
    assert_eq!(e.source_id.as_deref(), Some("abc"), "chat uses the message id, not the delivery id");
    assert_eq!(e.channel.as_ref().map(|c| c.id.as_str()), Some("777"));
    let EventKind::ChatMessage { actor, content, reply_to, .. } = e.kind else { panic!() };
    assert!(actor.roles.contains(Roles::MODERATOR) && actor.roles.contains(Roles::SUBSCRIBER));
    assert_eq!(reply_to.as_deref(), Some("parent-1"));
    assert!(matches!(&content.fragments[1], Fragment::Emote { url, .. } if url.contains("/25/static/")));
    assert!(matches!(&content.fragments[3], Fragment::Mention { login } if login == "streamer"));
}

#[test]
fn support_mapping_and_unknown_types() {
    let at = ferrocast_core::event::Millis(1);
    let gift = map::map(
        "channel.subscription.gift",
        "d",
        &json!({ "user_id": "1", "user_name": "G", "total": 5, "tier": "2000", "is_anonymous": false }),
        at,
    );
    assert!(
        matches!(&gift.kind, EventKind::GiftBatch { count: 5, tier: ferrocast_core::event::Tier::Tier2, gifter } if gifter.display_name == "G" && gifter.id.as_deref() == Some("1"))
    );
    let cleared = map::map(
        "channel.chat.clear_user_messages",
        "d6",
        &json!({ "target_user_id": "66", "target_user_login": "t", "target_user_name": "T" }),
        at,
    );
    assert!(matches!(&cleared.kind, EventKind::UserMessagesCleared { target } if target.id.as_deref() == Some("66")));
    let recipient = map::map(
        "channel.subscribe",
        "d2",
        &json!({ "user_id": "2", "user_name": "R", "tier": "1000", "is_gift": true }),
        at,
    );
    assert!(!recipient.kind.is_alertable(), "gift recipients don't alert one by one");
    let cheer =
        map::map("channel.cheer", "d3", &json!({ "is_anonymous": true, "bits": 100, "message": "Cheer100" }), at);
    let EventKind::PlatformGift { actor, value, .. } = cheer.kind else { panic!() };
    assert!(actor.anonymous);
    assert_eq!(value.amount, 100);
    let weird = map::map("channel.something_new", "d4", &json!({ "x": 1 }), at);
    assert!(matches!(weird.kind, EventKind::Unknown { .. }));
    assert!(weird.raw.is_some(), "unknown types keep their payload");
    let empty = map::map("channel.follow", "d5", &json!({}), at);
    assert!(matches!(&empty.kind, EventKind::Follow { actor } if actor.display_name == "Someone"), "lenient parsing");
}

#[test]
fn chat_mode_bodies() {
    let on = connector::mode_patch(ModeChange { mode: ChatMode::Slow, enabled: true, value: Some(1) });
    assert_eq!(on, json!({ "slow_mode": true, "slow_mode_wait_time": 3 }), "Twitch's minimum is 3 s");
    let f = connector::mode_patch(ModeChange { mode: ChatMode::FollowersOnly, enabled: true, value: Some(10) });
    assert_eq!(f["follower_mode_duration"], 10);
    assert_eq!(
        connector::mode_patch(ModeChange { mode: ChatMode::EmoteOnly, enabled: false, value: None }),
        json!({ "emote_mode": false })
    );
}

#[test]
fn backoff_grows_and_caps() {
    assert!(eventsub::backoff(1) < Duration::from_secs(2));
    assert!(eventsub::backoff(3) >= Duration::from_secs(4));
    assert!(eventsub::backoff(50) <= Duration::from_millis(60_500));
}

// ---------------------------------------------------------------- stream info (Studio)

fn connector_for(ep: &Endpoints, scopes: Vec<String>) -> crate::connector::TwitchConnector {
    let tokens = Tokens {
        access_token: "access-0".into(),
        refresh_token: "refresh-0".into(),
        expires_at: now_ms() + 3_600_000,
        scopes,
    };
    let auth = Arc::new(Auth::new(http_client(), ep.clone(), "client".into(), tokens, Arc::new(|_: &Tokens| Ok(()))));
    crate::connector::TwitchConnector { helix: Helix::new(auth), user_id: "111".into() }
}

#[tokio::test]
async fn stream_info_goes_to_modify_channel_with_the_game_looked_up() {
    use ferrocast_connector::Connector;
    use ferrocast_core::stream_info::{Category, CategoryIds, StreamInfo};
    let (st, ep) = fake().await;
    let c = connector_for(&ep, crate::auth::SCOPES.iter().map(|s| s.to_string()).collect());
    let info = StreamInfo {
        title: Some("Ranked grind".into()),
        category: Some(Category { name: "valorant".into(), ids: CategoryIds::default() }),
        tags: Some(vec!["English".into()]),
        language: Some("en".into()),
        ..Default::default()
    };
    let applied = c.update_stream_info(&info).await.unwrap();
    assert_eq!(applied, vec!["title", "category", "tags", "language"]);
    let body = st.lock().unwrap().channel_patches[0].clone();
    assert_eq!(body["game_id"], "516575", "found by exact name, case-blind");
    assert_eq!(body["broadcaster_language"], "en");
    assert_eq!(body["tags"], json!(["English"]));
    // A picked id is used as is; an unknown name is a clear refusal.
    let picked = StreamInfo {
        category: Some(Category {
            name: "Whatever".into(),
            ids: CategoryIds { twitch: Some("42".into()), ..Default::default() },
        }),
        ..Default::default()
    };
    c.update_stream_info(&picked).await.unwrap();
    assert_eq!(st.lock().unwrap().channel_patches[1]["game_id"], "42");
    let unknown = StreamInfo {
        category: Some(Category { name: "Valo".into(), ids: CategoryIds::default() }),
        ..Default::default()
    };
    let err = c.update_stream_info(&unknown).await.unwrap_err();
    assert!(err.to_string().contains("no category called \"Valo\""), "{err}");
    let blocked = StreamInfo { title: Some("please refuse".into()), ..Default::default() };
    assert!(matches!(c.update_stream_info(&blocked).await, Err(ferrocast_connector::ConnectorError::Refused { .. })));
    let hits = c.search_categories("val").await.unwrap();
    assert_eq!(hits.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), vec!["Valorant", "Valheim"]);
    assert_eq!(hits[0].image_url.as_deref(), Some("https://x/516575-52x72.jpg"));
    assert!(c.search_categories("  ").await.unwrap().is_empty());
}

#[tokio::test]
async fn an_old_sign_in_without_the_broadcast_scope_says_reconnect() {
    use ferrocast_connector::{Connector, ConnectorError};
    use ferrocast_core::stream_info::StreamInfo;
    let (st, ep) = fake().await;
    let info = StreamInfo { title: Some("x".into()), ..Default::default() };
    // Known scopes without it: refused before asking Twitch.
    let old = connector_for(&ep, vec!["user:read:chat".into()]);
    let err = old.update_stream_info(&info).await.unwrap_err();
    assert!(
        matches!(&err, ConnectorError::MissingScope { scope, .. } if scope == "channel:manage:broadcast"),
        "{err:?}"
    );
    assert!(st.lock().unwrap().channel_patches.is_empty());
    assert!(matches!(old.create_marker("x").await, Err(ConnectorError::MissingScope { .. })));
    // Scopes unknown: Twitch's own 401 "Missing scope" becomes the same answer, not "sign in".
    st.lock().unwrap().refuse_channel_scope = true;
    let unknown = connector_for(&ep, vec![]);
    let err = unknown.update_stream_info(&info).await.unwrap_err();
    assert!(matches!(err, ConnectorError::MissingScope { .. }), "{err:?}");
    // And it never spent the single-use refresh token on it (a missing scope isn't an expiry).
    assert_eq!(st.lock().unwrap().refreshes, 0, "a missing scope must not refresh the sign-in");
}

/// Saving the refreshed tokens failed (a keychain hiccup): they're still used, so the next
/// refresh doesn't present the refresh token Twitch already retired.
#[tokio::test]
async fn a_refresh_whose_save_fails_keeps_the_new_tokens() {
    let (st, ep) = fake().await;
    st.lock().unwrap().fail_next_with_401 = true;
    let tokens = Tokens {
        access_token: "access-0".into(),
        refresh_token: "refresh-0".into(),
        expires_at: now_ms() + 3_600_000,
        scopes: vec![],
    };
    let auth = Arc::new(Auth::new(
        http_client(),
        ep.clone(),
        "client".into(),
        tokens,
        Arc::new(|_: &Tokens| Err("the keychain is locked".to_string())),
    ));
    let helix = Helix::new(auth.clone());
    assert_eq!(helix.me().await.unwrap().id, "111", "the call still goes through");
    assert_eq!(st.lock().unwrap().refreshes, 1);
    assert_ne!(auth.access().await.unwrap(), "access-0", "the fresh access token is the one in use");
}

/// The keychain was only briefly locked: the next use saves the new tokens (the app may quit
/// long before the next refresh, and the saved refresh token is the retired one).
#[tokio::test]
async fn tokens_that_couldnt_be_saved_are_saved_at_the_next_use() {
    let (st, ep) = fake().await;
    st.lock().unwrap().fail_next_with_401 = true;
    let tokens = Tokens {
        access_token: "access-0".into(),
        refresh_token: "refresh-0".into(),
        expires_at: now_ms() + 3_600_000,
        scopes: vec![],
    };
    let saved = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let (sv, at) = (saved.clone(), attempts.clone());
    let auth = Arc::new(Auth::new(
        http_client(),
        ep,
        "client".into(),
        tokens,
        Arc::new(move |t: &Tokens| {
            // Locked for the first two tries.
            if at.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                return Err("the keychain is locked".to_string());
            }
            sv.lock().unwrap().push(t.refresh_token.clone());
            Ok(())
        }),
    ));
    let helix = Helix::new(auth.clone());
    helix.me().await.unwrap();
    assert!(saved.lock().unwrap().is_empty(), "the refresh's save failed");
    auth.access().await.unwrap();
    assert!(saved.lock().unwrap().is_empty(), "the second try failed too");
    // Not asked again at every call (a 30 s wait); after it, the next use saves.
    auth.access().await.unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2, "the Keychain was left alone for a while");
    auth.forget_save_cooldown();
    auth.access().await.unwrap();
    assert_eq!(saved.lock().unwrap().len(), 1, "the third try saved the new tokens");
    let before = attempts.load(std::sync::atomic::Ordering::SeqCst);
    auth.access().await.unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), before, "saved: no more tries");
}

#[tokio::test]
async fn markers_and_follow_dates() {
    use ferrocast_connector::Connector;
    let (st, ep) = fake().await;
    let c = connector_for(&ep, vec![]);
    c.create_marker("Raid from Bo\nwow").await.unwrap();
    assert_eq!(st.lock().unwrap().markers[0]["description"], "Raid from Bowow");
    assert_eq!(c.followed_at("222").await.unwrap(), Some(1_704_164_645_000));
    assert_eq!(c.followed_at("999").await.unwrap(), None);
}

#[tokio::test]
async fn ingest_is_the_key_and_the_nearest_secure_server() {
    use ferrocast_connector::{Connector, ConnectorError};
    let (_st, ep) = fake().await;
    let c = connector_for(&ep, crate::auth::SCOPES.iter().map(|s| s.to_string()).collect());
    let ing = c.ingest().await.unwrap();
    assert_eq!(ing.key, "live_123456_FakeKey");
    assert_eq!(ing.url, "rtmps://maa01.contribute.live-video.net/app", "the first available, secure");
    assert!(!format!("{ing:?}").contains("FakeKey"), "the key never shows in Debug");
    // An older sign-in without the scope is told to reconnect, before asking Twitch.
    let old = connector_for(&ep, vec!["user:read:chat".into()]);
    let err = old.ingest().await.unwrap_err();
    assert!(
        matches!(&err, ConnectorError::MissingScope { scope, .. } if scope == "channel:read:stream_key"),
        "{err:?}"
    );
    // The ingest list down: Twitch's own secure address.
    let down = Endpoints { ingest: "http://127.0.0.1:1".into(), ..ep.clone() };
    let c = connector_for(&down, crate::auth::SCOPES.iter().map(|s| s.to_string()).collect());
    assert_eq!(c.ingest().await.unwrap().url, crate::ingest::FALLBACK_INGEST);
}

#[test]
fn ingest_lists_are_read_leniently() {
    use crate::ingest::pick_ingest;
    assert_eq!(pick_ingest(&json!({})), None);
    assert_eq!(pick_ingest(&json!({ "ingests": [] })), None);
    assert_eq!(
        pick_ingest(&json!({ "ingests": [{ "url_template_secure": "rtmps://a/app/{stream_key}" }] })),
        Some("rtmps://a/app".into())
    );
    // Plain RTMP or a template without the key slot is skipped.
    assert_eq!(pick_ingest(&json!({ "ingests": [{ "url_template_secure": "rtmp://a/app/{stream_key}" }] })), None);
    assert_eq!(
        pick_ingest(
            &json!({ "ingests": [{ "url_template_secure": "rtmps://a/app" }, { "url_template_secure": "rtmps://b/app/{stream_key}" }] })
        ),
        Some("rtmps://b/app".into())
    );
}

// --- limits and the ingest list (M10-05, M10-07) ---------------------------------------

/// A Twitch that answers Helix requests from a script (status, `ratelimit-reset` header, body) and
/// counts them, and serves an ingest list that can be switched off. Plain HTTP over a socket.
async fn scripted_twitch(
    script: Vec<(u16, Option<i64>, serde_json::Value)>,
    ingests_up: Arc<std::sync::atomic::AtomicBool>,
) -> (Endpoints, Arc<std::sync::Mutex<(usize, usize)>>) {
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let queue = Arc::new(std::sync::Mutex::new(VecDeque::from(script)));
    let hits = Arc::new(std::sync::Mutex::new((0usize, 0usize))); // (helix, ingests)
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let (q, h) = (queue.clone(), hits.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let (q, h, up) = (q.clone(), h.clone(), ingests_up.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let (code, reset, body) = if path.starts_with("/ingests") {
                    h.lock().unwrap().1 += 1;
                    if up.load(Ordering::SeqCst) {
                        (
                            200,
                            None,
                            json!({ "ingests": [
                                { "name": "US East: Old (deprecated)", "availability": 1.0, "url_template_secure": "rtmps://old.example:443/app/{stream_key}" },
                                { "name": "US East: Ashburn", "availability": 1.0, "url_template_secure": "rtmps://ash.example:443/app/{stream_key}" },
                            ] }),
                        )
                    } else {
                        (502, None, json!({}))
                    }
                } else {
                    h.lock().unwrap().0 += 1;
                    q.lock().unwrap().pop_front().unwrap_or((
                        200,
                        None,
                        json!({ "data": [{ "id": "1", "login": "l", "display_name": "L" }] }),
                    ))
                };
                let body = body.to_string();
                let reset = reset.map(|r| format!("ratelimit-reset: {r}\r\n")).unwrap_or_default();
                let res = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\n{reset}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(res.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (Endpoints { ingest: base.clone(), id: base.clone(), api: base.clone(), eventsub: base }, hits)
}

fn helix_for(ep: Endpoints) -> Helix {
    let tokens = Tokens {
        access_token: "a".into(),
        refresh_token: "r".into(),
        expires_at: now_ms() + 3_600_000,
        scopes: vec![],
    };
    Helix::new(Arc::new(Auth::new(http_client(), ep, "client".into(), tokens, Arc::new(|_: &Tokens| Ok(())))))
}

/// A 429 that asks for a second is waited out and the request sent again, wherever Helix is used;
/// one that asks for longer is the person's to be told, not waited for.
#[tokio::test]
async fn a_short_429_is_waited_out_and_a_long_one_is_told() {
    let up = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let soon = now_ms() / 1000 + 1;
    let (ep, hits) =
        scripted_twitch(vec![(429, Some(soon), json!({ "message": "Too many requests" }))], up.clone()).await;
    let helix = helix_for(ep);
    assert_eq!(helix.me().await.unwrap().id, "1", "the second try went through");
    assert_eq!(hits.lock().unwrap().0, 2);

    let far = now_ms() / 1000 + 40;
    let (ep, hits) = scripted_twitch(vec![(429, Some(far), json!({}))], up).await;
    let err = helix_for(ep).me().await.unwrap_err();
    assert!(matches!(err, TwitchError::RateLimited(w) if w > Duration::from_secs(30)), "{err:?}");
    assert_eq!(hits.lock().unwrap().0, 1, "not tried again: 40 s is too long to hold a click");
}

/// The nearest server is read from Twitch's list once, not on every Go live; a list that can't be
/// read later uses the one picked before, and only with none ever read is it Twitch's own address.
#[tokio::test]
async fn the_ingest_list_is_read_once_and_a_blip_keeps_the_picked_server() {
    let up = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (ep, hits) = scripted_twitch(vec![], up.clone()).await;
    let helix = helix_for(ep.clone());
    assert_eq!(helix.nearest_ingest().await, "rtmps://ash.example:443/app", "the retired server is skipped");
    assert_eq!(helix.nearest_ingest().await, "rtmps://ash.example:443/app");
    assert_eq!(hits.lock().unwrap().1, 1, "the list was read once for two Go lives");
    // Kept for no time at all, with the list down: the one picked before, not the fallback.
    let helix = helix_for(ep.clone()).with_ingest_cache(Duration::ZERO);
    assert_eq!(helix.nearest_ingest().await, "rtmps://ash.example:443/app");
    up.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(helix.nearest_ingest().await, "rtmps://ash.example:443/app", "a blip doesn't change the server");
    // Never read, list down: Twitch's own secure address.
    assert_eq!(helix_for(ep).nearest_ingest().await, crate::ingest::FALLBACK_INGEST);
}

/// A Helix that refuses the token just issued: a missing scope says so; a plain 401 is a network-style
/// failure the first two times and a sign-out the third (not an endless loop of refreshes).
#[tokio::test]
async fn a_fresh_token_helix_refuses_names_the_scope_then_ends_in_a_sign_in() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn server(helix_body: &'static str) -> Endpoints {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (status, body) = if head.contains("/oauth2/token") {
                        (
                            200,
                            r#"{"access_token":"fresh","refresh_token":"r2","expires_in":3600,"scope":[]}"#.to_string(),
                        )
                    } else {
                        (401, helix_body.to_string())
                    };
                    let r = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(r.as_bytes()).await;
                });
            }
        });
        Endpoints { ingest: base.clone(), id: base.clone(), api: base.clone(), eventsub: base }
    }
    let tokens = || Tokens {
        access_token: "old".into(),
        refresh_token: "r".into(),
        expires_at: now_ms() + 3_600_000,
        scopes: vec![],
    };
    // (b) the permission to fix is named, not hidden as a network error.
    let ep = server(r#"{"status":401,"message":"Missing scope: channel:read:stream_key"}"#).await;
    let helix = Helix::new(Arc::new(Auth::new(http_client(), ep, "c".into(), tokens(), Arc::new(|_| Ok(())))));
    let e = helix.me().await.unwrap_err();
    assert!(matches!(e, TwitchError::MissingScope(_)), "{e:?}");
    // (a) a token refused every time ends in a sign-in, after two network-style failures.
    let ep = server(r#"{"status":401,"message":"Invalid OAuth token"}"#).await;
    let helix = Helix::new(Arc::new(Auth::new(http_client(), ep, "c".into(), tokens(), Arc::new(|_| Ok(())))));
    for _ in 0..2 {
        assert!(matches!(helix.me().await.unwrap_err(), TwitchError::Network(_)));
    }
    assert_eq!(helix.me().await.unwrap_err(), TwitchError::SignInNeeded);
}

#[test]
fn parse_stream_viewers_handles_live_zero_non_live_and_offline() {
    use crate::helix::parse_stream_viewers;
    assert_eq!(parse_stream_viewers(&json!({ "data": [{ "type": "live", "viewer_count": 42 }] })), Some(42));
    assert_eq!(parse_stream_viewers(&json!({ "data": [{ "type": "live", "viewer_count": 0 }] })), Some(0));
    assert_eq!(parse_stream_viewers(&json!({ "data": [{ "type": "", "viewer_count": 99 }] })), None);
    assert_eq!(parse_stream_viewers(&json!({ "data": [] })), None);
}

#[tokio::test]
async fn connector_viewer_count_reads_helix_streams_handles_offline_401_and_429() {
    use ferrocast_connector::{Connector, ConnectorError};
    use ferrocast_core::event::Platform;

    let (st, ep) = fake().await;
    let saved = Arc::new(Mutex::new(Vec::new()));
    let c = TwitchConnector { helix: Helix::new(auth_for(&ep, saved)), user_id: "111".into() };

    assert_eq!(c.viewer_count().await.unwrap(), None, "empty data means offline");

    st.lock().unwrap().streams_data =
        Some(json!([{ "id": "s1", "user_id": "111", "type": "live", "viewer_count": 318 }]));
    assert_eq!(c.viewer_count().await.unwrap(), Some(318));

    st.lock().unwrap().streams_data =
        Some(json!([{ "id": "s1", "user_id": "111", "type": "live", "viewer_count": 0 }]));
    assert_eq!(c.viewer_count().await.unwrap(), Some(0), "0 viewers while live is still Some(0)");

    st.lock().unwrap().fail_next_with_401 = true;
    assert_eq!(c.viewer_count().await.unwrap(), Some(0), "401 refreshes token and retries");
    assert_eq!(st.lock().unwrap().refreshes, 1);

    st.lock().unwrap().fail_next_streams_429 = true;
    let err = c.viewer_count().await.unwrap_err();
    assert!(
        matches!(err, ConnectorError::RateLimited { platform: Platform::Twitch, .. }),
        "expected Twitch RateLimited, got {err:?}"
    );
}

#[tokio::test]
async fn channel_totals_read_followers_and_subscribers_and_say_when_a_channel_has_no_subscribers() {
    use ferrocast_connector::{Connector, ConnectorError};
    use ferrocast_core::totals::{TotalMetric, TotalReading};

    let (st, ep) = fake().await;
    let c = connector_for(&ep, vec![]);

    st.lock().unwrap().follower_total = 1904;
    assert_eq!(
        c.channel_total(TotalMetric::Followers).await.unwrap(),
        TotalReading::Count { value: 1904, rounded: false }
    );

    // An Affiliate: the subscriber `total`, one row asked for.
    {
        let mut s = st.lock().unwrap();
        s.broadcaster_type = "affiliate".into();
        s.subscriber_total = 77;
    }
    assert_eq!(
        c.channel_total(TotalMetric::PaidSubs).await.unwrap(),
        TotalReading::Count { value: 77, rounded: false }
    );
    {
        let s = st.lock().unwrap();
        let q = s.subscription_queries.last().unwrap();
        assert_eq!(q.get("broadcaster_id").map(String::as_str), Some("111"));
        assert_eq!(q.get("first").map(String::as_str), Some("1"));
    }

    // Twitch's 400 for a channel that isn't an Affiliate is an answer ("not available"), not an error.
    {
        let mut s = st.lock().unwrap();
        s.broadcaster_type = String::new();
        s.refuse_subscriptions_400 = true;
    }
    let c = connector_for(&ep, vec![]);
    assert_eq!(
        c.channel_total(TotalMetric::PaidSubs).await.unwrap(),
        TotalReading::Unavailable { reason: "needs_affiliate" }
    );

    // The same 400 for an Affiliate is a real refusal: never read as "no subscribers".
    st.lock().unwrap().broadcaster_type = "partner".into();
    let c = connector_for(&ep, vec![]);
    let err = c.channel_total(TotalMetric::PaidSubs).await.unwrap_err();
    assert!(matches!(err, ConnectorError::Refused { .. }), "{err:?}");
}

#[tokio::test]
async fn channel_totals_of_an_old_sign_in_say_reconnect() {
    use ferrocast_connector::{Connector, ConnectorError};
    use ferrocast_core::totals::TotalMetric;

    let (_st, ep) = fake().await;
    let c = connector_for(&ep, vec!["chat:read".into()]);
    for metric in [TotalMetric::Followers, TotalMetric::PaidSubs] {
        let err = c.channel_total(metric).await.unwrap_err();
        assert!(matches!(err, ConnectorError::MissingScope { .. }), "{metric:?}: {err:?}");
    }
}

#[tokio::test]
async fn native_poll_capabilities_respect_broadcaster_type_before_scope() {
    use ferrocast_connector::Connector;
    use ferrocast_core::poll::PollCapabilityMode;

    assert!(crate::auth::SCOPES.contains(&crate::auth::POLL_MANAGE_SCOPE));

    // Non-affiliate missing poll scope still reports ChatFallback (never asks to reconnect).
    let (st, ep) = fake().await;
    let c_non_aff = connector_for(&ep, vec!["user:read:chat".into()]);
    let cap = c_non_aff.poll_capability().await.unwrap();
    assert_eq!(cap.mode, PollCapabilityMode::ChatFallback);
    assert_eq!(cap.reason.as_deref(), Some("requires_affiliate"));

    // Affiliate missing channel:manage:polls reports ReconnectNeeded.
    let (st_aff, ep_aff) = fake().await;
    st_aff.lock().unwrap().broadcaster_type = "affiliate".into();
    let c_aff_old = connector_for(&ep_aff, vec!["user:read:chat".into()]);
    let cap_old = c_aff_old.poll_capability().await.unwrap();
    assert_eq!(cap_old.mode, PollCapabilityMode::ReconnectNeeded);
    assert_eq!(cap_old.reason.as_deref(), Some("needs_scope"));

    // Partner with channel:manage:polls reports Native with Twitch limits.
    st.lock().unwrap().broadcaster_type = "partner".into();
    let c_partner = connector_for(&ep, crate::auth::SCOPES.iter().map(|s| s.to_string()).collect());
    let cap_ok = c_partner.poll_capability().await.unwrap();
    assert_eq!(cap_ok.mode, PollCapabilityMode::Native);
    assert_eq!(cap_ok.reason, None);
    assert_eq!(cap_ok.limits.question_chars, 60);
    assert_eq!(cap_ok.limits.option_chars, 25);
    assert!(cap_ok.limits.supports_no_timer);
}

#[tokio::test]
async fn native_poll_lifecycle_create_poll_get_end_and_failures() {
    use ferrocast_connector::{Connector, ConnectorError, NativePollSpec};

    let (st, ep) = fake().await;
    st.lock().unwrap().broadcaster_type = "affiliate".into();
    let scopes: Vec<String> = crate::auth::SCOPES.iter().map(|s| s.to_string()).collect();
    let c = connector_for(&ep, scopes.clone());

    // Pre-flight character limits fail locally without issuing a Helix call.
    let too_long =
        NativePollSpec { question: "x".repeat(61), options: vec!["A".into(), "B".into()], duration_s: Some(60) };
    assert!(matches!(c.create_native_poll(&too_long).await, Err(ConnectorError::Refused { .. })));
    let bad_opt =
        NativePollSpec { question: "Map?".into(), options: vec!["A".into(), "y".repeat(26)], duration_s: Some(60) };
    assert!(matches!(c.create_native_poll(&bad_opt).await, Err(ConnectorError::Refused { .. })));
    assert!(st.lock().unwrap().poll_requests.is_empty());

    // No-timer poll creates with Twitch's 1800s max and ends early with TERMINATED.
    let spec = NativePollSpec {
        question: "Which map?".into(),
        options: vec!["Ascent".into(), "Bind".into()],
        duration_s: None,
    };
    let created = c.create_native_poll(&spec).await.unwrap();
    assert_eq!(created.external_id, "tw-poll-1");
    assert_eq!(created.counts, vec![0, 0]);
    assert!(!created.ended);
    assert_eq!(st.lock().unwrap().poll_requests[0]["duration"], 1800);
    assert_eq!(st.lock().unwrap().poll_requests[0]["title"], "Which map?");

    // Simulate incoming votes in fake storage and verify get_native_poll reads them.
    {
        let mut guard = st.lock().unwrap();
        guard.native_polls[0]["choices"][0]["votes"] = json!(7);
        guard.native_polls[0]["choices"][1]["votes"] = json!(3);
    }
    let polled = c.get_native_poll(&created.external_id).await.unwrap().unwrap();
    assert_eq!(polled.counts, vec![7, 3]);
    assert!(!polled.ended);

    let ended = c.end_native_poll(&created.external_id).await.unwrap().unwrap();
    assert!(ended.ended);
    assert_eq!(ended.counts, vec![7, 3]);
    assert_eq!(st.lock().unwrap().poll_requests[1]["status"], "TERMINATED");

    // Pre-3.8.0 scopes or Twitch 401 Missing scope returns MissingScope.
    let old = connector_for(&ep, vec!["user:read:chat".into()]);
    assert!(matches!(
        old.create_native_poll(&spec).await,
        Err(ConnectorError::MissingScope { scope, .. }) if scope == crate::auth::POLL_MANAGE_SCOPE
    ));
    st.lock().unwrap().refuse_poll_scope = true;
    let unknown_scopes = connector_for(&ep, vec![]);
    assert!(matches!(unknown_scopes.create_native_poll(&spec).await, Err(ConnectorError::MissingScope { .. })));
    let after_missing = unknown_scopes.poll_capability().await.unwrap();
    assert_eq!(after_missing.mode, ferrocast_core::poll::PollCapabilityMode::ReconnectNeeded);
    assert_eq!(after_missing.reason.as_deref(), Some("needs_scope"));

    // 403 non-affiliate caches non-affiliate so capability stops advertising Native.
    let (st2, ep2) = fake().await;
    let c2 = connector_for(&ep2, scopes);
    assert!(matches!(c2.create_native_poll(&spec).await, Err(ConnectorError::Refused { .. })));
    assert_eq!(c2.poll_capability().await.unwrap().reason.as_deref(), Some("requires_affiliate"));
    drop(st2);
}

#[tokio::test]
async fn optional_eventsub_poll_topics_map_events_and_skip_missing_scope() {
    let (st, ep) = fake().await;
    st.lock().unwrap().refuse_poll_subs = true;
    let helix = Helix::new(auth_for(&ep, Arc::default()));
    let (sink, mut rx) = mpsc::channel(64);
    tokio::spawn(eventsub::run(helix, "111".into(), ep.eventsub.clone(), sink));

    // Only channel.ad_break.begin triggers ScopesMissing; optional channel.poll.* skip silently.
    let first = next_event(&mut rx).await;
    assert!(
        matches!(&first.kind, EventKind::Connector(ConnectorStatus::ScopesMissing { scopes }) if scopes == &["channel.ad_break.begin"]),
        "{first:?}"
    );
    let connected = next_event(&mut rx).await;
    assert!(matches!(connected.kind, EventKind::Connector(ConnectorStatus::Connected)));

    // Map begin / progress / end notifications into EventKind::NativePoll.
    let at = ferrocast_core::event::Millis(100);
    let progress = map::map(
        "channel.poll.progress",
        "d-prog",
        &json!({
            "id": "tw-poll-9",
            "status": "active",
            "choices": [
                { "id": "c1", "title": "A", "votes": 4, "channel_points_votes": 1 },
                { "id": "c2", "title": "B", "votes": 9, "channel_points_votes": 0 }
            ]
        }),
        at,
    );
    assert!(matches!(
        &progress.kind,
        EventKind::NativePoll { poll_id, counts, ended: false } if poll_id == "tw-poll-9" && counts == &[4, 9]
    ));

    let ended = map::map(
        "channel.poll.end",
        "d-end",
        &json!({
            "id": "tw-poll-9",
            "status": "terminated",
            "choices": [{ "votes": 5 }, { "votes": 10 }]
        }),
        at,
    );
    assert!(matches!(
        &ended.kind,
        EventKind::NativePoll { poll_id, counts, ended: true } if poll_id == "tw-poll-9" && counts == &[5, 10]
    ));
}

#[tokio::test]
async fn eventsub_403_missing_proper_authorization_is_classified_as_missing_scope() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = l.accept().await {
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":"Forbidden","status":403,"message":"subscription missing proper authorization"}"#;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    let res = http_client().get(format!("http://{addr}/403")).send().await.unwrap();
    let err = TwitchError::from_response(res).await;
    assert!(matches!(err, TwitchError::MissingScope(_)), "expected MissingScope, got {err:?}");
}
