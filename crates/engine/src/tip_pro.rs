//! Pro tip page branding and goal (API.md §9.2): the engine passes the dashboard's calls to
//! the relay with this install's identity. The relay checks Pro, stores the colours, images
//! and goal, and draws the public pages; nothing here is kept on the PC.

use reqwest::Method;
use serde_json::Value;

use crate::{Engine, EngineError};

/// `avatar` or `banner`.
pub const TIP_IMAGES: [&str; 2] = ["avatar", "banner"];

fn image_path(kind: &str) -> Result<String, EngineError> {
    if TIP_IMAGES.contains(&kind) {
        Ok(format!("/v1/pro/tips/brand/{kind}"))
    } else {
        Err(EngineError::Missing {
            code: "not_found",
            message: "There's no such tip page image.",
            hint: "Use avatar or banner.",
        })
    }
}

impl Engine {
    /// The colours and image links (`GET /v1/pro/tips/brand`).
    pub async fn tip_brand(&self) -> Result<Value, EngineError> {
        self.pro_call(Method::GET, "/v1/pro/tips/brand", None).await
    }

    /// Saves `{accent, background, text}`; the answer lists any contrast fixes.
    pub async fn save_tip_brand(&self, body: Value) -> Result<Value, EngineError> {
        self.pro_call(Method::PUT, "/v1/pro/tips/brand", Some(body)).await
    }

    /// Back to the default colours (the images stay).
    pub async fn reset_tip_brand(&self) -> Result<(), EngineError> {
        self.pro_raw(Method::DELETE, "/v1/pro/tips/brand", None).await.map(|_| ())
    }

    /// Uploads an avatar or banner (PNG, JPEG or WebP); the relay re-encodes it.
    pub async fn save_tip_image(&self, kind: &str, content_type: &str, bytes: Vec<u8>) -> Result<Value, EngineError> {
        let path = image_path(kind)?;
        self.pro_raw(Method::PUT, &path, Some((content_type, bytes))).await?.ok_or_else(|| {
            EngineError::Unavailable("The relay saved the image but didn't say where. Reload Tips.".into())
        })
    }

    pub async fn delete_tip_image(&self, kind: &str) -> Result<(), EngineError> {
        let path = image_path(kind)?;
        self.pro_raw(Method::DELETE, &path, None).await.map(|_| ())
    }

    /// The goal with what it raised, or 404 `not_found` without one.
    pub async fn tip_goal(&self) -> Result<Value, EngineError> {
        self.pro_call(Method::GET, "/v1/pro/tips/goal", None).await
    }

    /// Saves `{title, target, currency, ends_at?}`.
    pub async fn save_tip_goal(&self, body: Value) -> Result<Value, EngineError> {
        self.pro_call(Method::PUT, "/v1/pro/tips/goal", Some(body)).await
    }

    pub async fn delete_tip_goal(&self) -> Result<(), EngineError> {
        self.pro_raw(Method::DELETE, "/v1/pro/tips/goal", None).await.map(|_| ())
    }

    /// Creator Page settings (`{live, next, work, links}`).
    pub async fn tip_creator(&self) -> Result<Value, EngineError> {
        self.pro_call(Method::GET, "/v1/pro/tips/creator", None).await
    }

    /// Saves Creator Page settings on the relay.
    pub async fn save_tip_creator(&self, body: Value) -> Result<Value, EngineError> {
        let saved = self.pro_call(Method::PUT, "/v1/pro/tips/creator", Some(body)).await?;
        // "Live now" travels over the relay link.
        self.ensure_relay_link();
        Ok(saved)
    }

    /// Turns off all Creator Page parts.
    pub async fn delete_tip_creator(&self) -> Result<(), EngineError> {
        self.pro_raw(Method::DELETE, "/v1/pro/tips/creator", None).await.map(|_| ())
    }

    /// Returns a `/v1/link` message when the PC's live state changes.
    /// `sent` is what this connection last told the relay (`None`: nothing yet).
    pub(crate) fn creator_live_frame(&self, sent: &mut Option<bool>) -> Option<String> {
        let live = self.is_live() || self.golive_live_without_account();
        if *sent == Some(live) {
            return None;
        }
        *sent = Some(live);
        Some(serde_json::json!({ "type": "live", "live": live }).to_string())
    }
}

/// Pro's own tip address (API.md §9.2, "Your own address"): the relay adds it to Cloudflare
/// and answers with the DNS record to add and its status; nothing is kept on the PC.
impl Engine {
    /// The address and its status, or 404 `not_found` without one.
    pub async fn tip_domain(&self) -> Result<Value, EngineError> {
        self.pro_call(Method::GET, "/v1/pro/tips/domain", None).await
    }

    /// Adds `{hostname}`; the answer has the CNAME and TXT records to add. The relay's status
    /// comes back too: 201 for a new address, 200 when it's the one this tip page has, and
    /// 409 `domain_taken` with `proof` (the TXT record that would let this PC adopt a
    /// hostname Cloudflare already has), passed on as the error body plus that record.
    pub async fn save_tip_domain(&self, body: Value) -> Result<(u16, Value), EngineError> {
        let (status, v) = self
            .pro_call_passing(Method::PUT, "/v1/pro/tips/domain", Some(body), |s, v| s == 409 && v["proof"].is_object())
            .await?;
        if status != 409 {
            return Ok((status, v));
        }
        // Only the known fields, as strings: nothing else from the relay's answer goes on.
        let t = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or("").to_string();
        Ok((
            409,
            serde_json::json!({
                "error": { "code": "domain_taken", "message": t("/error/message"), "hint": t("/error/hint") },
                "proof": { "type": "TXT", "name": t("/proof/name"), "host": t("/proof/host"), "value": t("/proof/value") },
            }),
        ))
    }

    /// Removes it from Cloudflare and the relay (the usual tip link keeps working).
    pub async fn delete_tip_domain(&self) -> Result<(), EngineError> {
        self.pro_raw(Method::DELETE, "/v1/pro/tips/domain", None).await.map(|_| ())
    }
}

/// Settings key storing this PC's `item_code -> media_id` choices for Paid Menu Sound items.
const MENU_SOUNDS_KEY: &str = "tip_menu_sounds";
const MAX_MENU_ITEMS: usize = 100;

pub(crate) fn tip_provider_key(p: ferrocast_core::event::TipProvider) -> &'static str {
    use ferrocast_core::event::TipProvider;
    match p {
        TipProvider::Razorpay => "razorpay",
        TipProvider::Stripe => "stripe",
        TipProvider::KoFi => "ko_fi",
        TipProvider::Paypal => "paypal",
    }
}

fn valid_request_segment(s: &str, what: &str) -> Result<String, EngineError> {
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.len() > 200
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f || matches!(b, b'/' | b'\\'))
    {
        return Err(EngineError::Invalid(format!("{what} isn't valid.")));
    }
    Ok(trimmed.to_string())
}

fn annotate_menu_sounds(view: &mut Value, sounds: &std::collections::BTreeMap<String, String>) {
    let Some(items) = view.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        let Some(obj) = item.as_object_mut() else { continue };
        let code = obj.get("code").and_then(Value::as_str);
        let sound = code.and_then(|c| sounds.get(c)).map(|id| Value::String(id.clone())).unwrap_or(Value::Null);
        obj.insert("sound".into(), sound);
    }
}

impl Engine {
    /// Fetches the Paid Menu from the relay and merges this PC's sound choices per item code,
    /// pruning any stored sound choices whose item code is no longer a sound item on the menu.
    pub async fn tip_menu(&self) -> Result<Value, EngineError> {
        let mut view = self.pro_call(Method::GET, "/v1/pro/tips/menu", None).await?;
        // Only a save drops old choices: a read racing one would see the list from before it and
        // drop the sound just picked.
        let sounds = self
            .db(|s| {
                let map: Option<std::collections::BTreeMap<String, String>> =
                    ferrocast_store::repo::settings::get(s, MENU_SOUNDS_KEY)?;
                Ok(map.unwrap_or_default())
            })
            .await?;
        annotate_menu_sounds(&mut view, &sounds);
        Ok(view)
    }

    /// Saves the Paid Menu on the relay and persists validated local sound choices by item code,
    /// dropping choices for codes removed from the menu.
    pub async fn save_tip_menu(&self, mut body: Value) -> Result<Value, EngineError> {
        let Some(root) = body.as_object_mut() else {
            return Err(EngineError::Invalid("The menu payload must be a JSON object.".into()));
        };
        let Some(items) = root.get_mut("items").and_then(Value::as_array_mut) else {
            return Err(EngineError::Invalid("items must be an array.".into()));
        };
        if items.len() > MAX_MENU_ITEMS {
            return Err(EngineError::Invalid(format!("The menu can have at most {MAX_MENU_ITEMS} items.")));
        }

        let mut choices: Vec<(Option<String>, Option<String>)> = Vec::with_capacity(items.len());
        let mut to_check: Vec<String> = Vec::new();
        for item in items.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                return Err(EngineError::Invalid("Each menu item must be a JSON object.".into()));
            };
            let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let code =
                obj.get("code").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
            let sound_raw = obj.remove("sound");
            let sound = match sound_raw {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        if kind != "sound" {
                            return Err(EngineError::Invalid("sound is only used for \"sound\" items.".into()));
                        }
                        if t.len() > 128 || t.contains(['/', '\\']) {
                            return Err(EngineError::Invalid("That sound id isn't valid.".into()));
                        }
                        to_check.push(t.to_string());
                        Some(t.to_string())
                    }
                }
                Some(_) => {
                    return Err(EngineError::Invalid("sound must be a media id string or null.".into()));
                }
            };
            choices.push((code, sound));
        }

        if !to_check.is_empty() {
            self.db(move |s| {
                for id in to_check {
                    match ferrocast_store::repo::media::get(s, &id)? {
                        Some((m, _)) if m.kind == ferrocast_store::repo::media::MediaKind::Sound => {}
                        Some(_) => {
                            return Err(ferrocast_store::StoreError::Conflict(
                                "Choose an audio file from your media library for a sound item.".into(),
                            ));
                        }
                        None => {
                            return Err(ferrocast_store::StoreError::NotFound("sound"));
                        }
                    }
                }
                Ok(())
            })
            .await
            .map_err(|e| match e {
                EngineError::Store(ferrocast_store::StoreError::NotFound(_)) => {
                    EngineError::Invalid("That sound file isn't in your media library.".into())
                }
                EngineError::Store(ferrocast_store::StoreError::Conflict(msg)) => EngineError::Invalid(msg),
                other => other,
            })?;
        }

        // Two saves at once must not leave one's menu with the other's sounds.
        let _saving = self.inner.menu_save.lock().await;
        let mut saved = self.pro_call(Method::PUT, "/v1/pro/tips/menu", Some(body)).await?;
        let saved_len = saved.get("items").and_then(Value::as_array).map_or(0, Vec::len);
        let mut next_sounds = std::collections::BTreeMap::new();
        if let Some(saved_items) = saved.get("items").and_then(Value::as_array) {
            for (idx, item) in saved_items.iter().enumerate() {
                let Some(code) = item.get("code").and_then(Value::as_str) else { continue };
                if item.get("kind").and_then(Value::as_str) != Some("sound") {
                    continue;
                }
                let picked = if saved_len == choices.len() {
                    choices[idx].1.clone()
                } else {
                    choices.iter().find(|(c, _)| c.as_deref() == Some(code)).and_then(|(_, s)| s.clone())
                };
                if let Some(media_id) = picked {
                    next_sounds.insert(code.to_string(), media_id);
                }
            }
        }
        let persisted = next_sounds.clone();
        self.db(move |s| ferrocast_store::repo::settings::set(s, MENU_SOUNDS_KEY, &persisted)).await?;
        annotate_menu_sounds(&mut saved, &next_sounds);
        Ok(saved)
    }

    /// Reads local Paid Menu requests (`open` first, then newest). Works even without Pro.
    pub async fn tip_requests(
        &self,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ferrocast_store::repo::requests::RequestsPage, EngineError> {
        let parsed = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => Some(
                ferrocast_store::repo::requests::decode_cursor(c)
                    .ok_or_else(|| EngineError::Invalid("That requests cursor isn't valid.".into()))?,
            ),
            None => None,
        };
        self.db(move |s| ferrocast_store::repo::requests::list(s, parsed.as_ref(), limit)).await
    }

    /// Marks a Paid Menu request as `"done"` or `"open"` and notifies the dashboard live socket.
    pub async fn set_tip_request_state(
        &self,
        provider: &str,
        payment_id: &str,
        state: &str,
    ) -> Result<ferrocast_store::repo::requests::TipRequest, EngineError> {
        let provider = valid_request_segment(provider, "provider")?;
        let payment_id = valid_request_segment(payment_id, "payment_id")?;
        if !matches!(state, "open" | "done") {
            return Err(EngineError::Invalid("Request state must be \"open\" or \"done\".".into()));
        }
        let st_str = state.to_string();
        let now_ms = crate::now().0;
        let Some((row, changed, open_count)) = self
            .db(move |s| ferrocast_store::repo::requests::set_state(s, &provider, &payment_id, &st_str, now_ms))
            .await?
        else {
            return Err(EngineError::NotFound("request"));
        };
        if changed {
            self.send_live(crate::frames::LiveFrame::new(
                "tip_requests",
                &serde_json::json!({ "open_count": open_count }),
            ));
        }
        Ok(row)
    }

    /// Resolves the local sound media id for a captured Sound request, returning `None` when no
    /// sound was chosen or the media file is missing/not audio so callers fall back cleanly.
    pub(crate) async fn resolve_menu_sound(
        &self,
        provider: ferrocast_core::event::TipProvider,
        payment_ref: &str,
    ) -> Option<String> {
        let p = tip_provider_key(provider).to_string();
        let pid = payment_ref.to_string();
        match self
            .db(move |s| {
                let Some(req) = ferrocast_store::repo::requests::get(s, &p, &pid)? else {
                    return Ok(None);
                };
                if req.kind != "sound" || req.code.is_empty() {
                    return Ok(None);
                }
                let sounds: std::collections::BTreeMap<String, String> =
                    ferrocast_store::repo::settings::get(s, MENU_SOUNDS_KEY)?.unwrap_or_default();
                let Some(media_id) = sounds.get(&req.code) else {
                    return Ok(None);
                };
                Ok(match ferrocast_store::repo::media::get(s, media_id)? {
                    Some((m, path)) if m.kind == ferrocast_store::repo::media::MediaKind::Sound && path.is_file() => {
                        Some(m.id)
                    }
                    _ => None,
                })
            })
            .await
        {
            Ok(found) => found,
            Err(err) => {
                tracing::warn!(%err, "couldn't check custom sound for tip request; using default alert sound");
                None
            }
        }
    }
}

#[cfg(test)]
mod paid_menu_tests {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    use ferrocast_core::design::AlertDesignView;
    use ferrocast_core::event::{EventKind, Millis, PaymentStatus};
    use ferrocast_core::goal::{Goal, GoalKind};
    use ferrocast_core::money::Money;
    use ferrocast_core::tts::TtsPolicy;
    use ferrocast_secrets::Secrets;
    use ferrocast_store::repo;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message;
    use tracing::Subscriber;
    use tracing::field::{Field, Visit};
    use tracing::instrument::WithSubscriber;
    use tracing::span::{Attributes, Id, Record};

    use crate::{Engine, PlatformApps};

    struct VecLog(Arc<Mutex<Vec<String>>>);

    struct StrVisitor(String);
    impl Visit for StrVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={value:?}", field.name()));
        }
    }

    impl Subscriber for VecLog {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut vis = StrVisitor(String::new());
            event.record(&mut vis);
            self.0.lock().unwrap().push(vis.0);
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    #[tokio::test]
    async fn ask_and_private_messages_stay_out_of_every_output_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        let engine = Engine::start_with(dir.path(), secrets, PlatformApps::default()).await.unwrap();

        // Enable TTS (with zero threshold), automations on Support, Discord settings, and capture all outputs.
        let tts = TtsPolicy {
            enabled: true,
            hold_for_approval: true,
            min_amounts: vec![Money::new(0, "INR")],
            ..Default::default()
        };
        engine.save_tts(tts).await.unwrap();

        let auto_rule = crate::automation::Rule {
            id: "r_sup".into(),
            name: "Thank".into(),
            on: true,
            when: crate::automation::When::Support,
            then: vec![crate::automation::Step::Chat { text: "ty {name}".into() }],
            cooldown_s: 3,
        };
        engine.set_automations(vec![auto_rule]).unwrap();

        let mut live_rx = engine.subscribe_live();
        let mut ov_rx = engine.subscribe_overlays();

        let logs = Arc::new(Mutex::new(Vec::new()));
        let sub = tracing::Dispatch::new(VecLog(logs.clone()));

        let secret_msg = "SecretGameID_42 <img src=x onerror=alert(1)>\u{202E}evil";
        let viewer_name = "SecretViewerAsha";
        let payment_id = "pi_private_999";

        let ask_payload = json!({
            "provider": "stripe",
            "status": "captured",
            "payment_id": payment_id,
            "amount_minor": 20_000,
            "digits": 2,
            "currency": "INR",
            "name": viewer_name,
            "message": secret_msg,
            "at": crate::now().0,
            "private": true,
            "menu": { "code": "M1", "kind": "ask", "title": "Pick game", "amount": 20_000, "currency": "INR" }
        });

        async {
            engine.try_handle_relay_item("tip", &ask_payload).await.unwrap();
        }
        .with_subscriber(sub.clone())
        .await;

        // 1. Written ONLY to `requests`.
        let req =
            engine.db(|s| repo::requests::get(s, "stripe", "pi_private_999")).await.unwrap().expect("request saved");
        assert_eq!(req.message, secret_msg);
        assert_eq!(req.viewer, viewer_name);
        assert_eq!(req.state, "open");

        // 2. Live frames: event frame and tip_requests frame must not carry the secret words.
        let mut saw_event = false;
        let mut saw_tip_req = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !(saw_event && saw_tip_req) {
                let f = live_rx.recv().await.unwrap();
                assert!(!f.text.contains("SecretGameID_42"), "live frame leaked private message: {}", f.text);
                let v: Value = serde_json::from_str(&f.text).unwrap();
                if v["type"] == "event" {
                    saw_event = true;
                    assert!(v["data"]["kind"]["message"].is_null());
                    assert_eq!(v["data"]["item_title"], "Pick game");
                } else if v["type"] == "tip_requests" {
                    saw_tip_req = true;
                    assert_eq!(v["data"]["open_count"], 1);
                }
            }
        })
        .await
        .expect("live frames arrived");

        // 3. Overlays: alert and event frames show name, amount, and item title — never the secret words.
        let mut saw_alert = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !saw_alert {
                let f = ov_rx.recv().await.unwrap();
                assert!(!f.text.contains("SecretGameID_42"), "overlay frame leaked private message: {}", f.text);
                let v: Value = serde_json::from_str(&f.text).unwrap();
                if v["type"] == "alert" {
                    saw_alert = true;
                    let title = v["data"]["title"].as_str().unwrap();
                    let body = v["data"]["body"].as_str().unwrap();
                    assert!(title.contains(viewer_name) && title.contains("₹200"), "{title}");
                    assert_eq!(body, "Pick game");
                    let dv: Option<AlertDesignView> = serde_json::from_value(v["data"]["design"].clone()).ok();
                    if let Some(d) = dv {
                        let b: String = d.body_parts.iter().map(|p| p.text.as_str()).collect();
                        assert_eq!(b, "Pick game");
                    }
                }
            }
        })
        .await
        .expect("overlay alert arrived");

        // 4. Stored event DB, plugins payload, TTS pending, history, discord, labels, and pack export (zip + tips.csv).
        let stored_events = engine.events(None, 50, vec![]).await.unwrap();
        assert_eq!(stored_events.len(), 1);
        let ev = &stored_events[0];
        assert!(matches!(&ev.kind, EventKind::Tip { message: None, .. }));
        assert!(!serde_json::to_string(ev).unwrap().contains("SecretGameID_42"));
        let plugin_v = crate::plugins::event_for_plugins(ev);
        assert!(plugin_v.get("text").is_none());
        assert!(!plugin_v.to_string().contains("SecretGameID_42"));

        // Replaying the stored Ask event shows the item title without ever exposing the private words.
        engine.queue_skip().await;
        engine.replay(&ev.id).await.unwrap();
        let replay_alert = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let f = ov_rx.recv().await.unwrap();
                assert!(!f.text.contains("SecretGameID_42"), "replay leaked private message: {}", f.text);
                let v: Value = serde_json::from_str(&f.text).unwrap();
                if v["type"] == "alert" {
                    return v;
                }
            }
        })
        .await
        .expect("replayed alert arrived");
        assert_eq!(replay_alert["data"]["body"], "Pick game");

        let pending_tts = engine.db(repo::events::pending_tts).await.unwrap();
        assert!(pending_tts.is_empty(), "Ask never triggers TTS or holds private text");

        let labels_map = engine.all_labels().await;
        for (k, v) in &labels_map {
            assert!(!v.contains("SecretGameID_42"), "label {k} leaked secret: {v}");
        }

        for key in ["history_upload", "discord_pro"] {
            let val: Option<Value> = engine.db(move |s| repo::settings::get(s, key)).await.unwrap();
            if let Some(v) = val {
                assert!(!v.to_string().contains("SecretGameID_42"), "{key} leaked secret");
            }
        }

        let pack_path = dir.path().join("test-export.ferropack");
        let p_clone = pack_path.clone();
        engine.db(move |s| ferrocast_store::pack::export(s, &p_clone, "4.4.1")).await.unwrap();
        let file = std::fs::File::open(&pack_path).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        for idx in 0..zip.len() {
            let mut entry = zip.by_index(idx).unwrap();
            let entry_name = entry.name().map(|n| n.to_string()).unwrap_or_else(|_| idx.to_string());
            let mut s = String::new();
            let _ = entry.read_to_string(&mut s);
            assert!(!s.contains("SecretGameID_42"), "export entry {entry_name} leaked private words");
        }

        // 5. Private-but-not-matched (private: true, no menu) keeps item fields empty and keeps words out of Event.
        let unmatched = json!({
            "provider": "razorpay",
            "status": "captured",
            "payment_id": "pay_unmatched_1",
            "amount_minor": 10_000,
            "digits": 2,
            "currency": "INR",
            "name": "Ravi",
            "message": "Underpaid private secret",
            "at": crate::now().0,
            "private": true
        });
        engine.try_handle_relay_item("tip", &unmatched).await.unwrap();
        let req_un = engine.db(|s| repo::requests::get(s, "razorpay", "pay_unmatched_1")).await.unwrap().unwrap();
        assert_eq!((req_un.code.as_str(), req_un.kind.as_str(), req_un.title.as_str(), req_un.price), ("", "", "", 0));
        assert_eq!(
            (req_un.paid, req_un.message.as_str(), req_un.state.as_str()),
            (10_000, "Underpaid private secret", "open")
        );
        let all_events = engine.events(None, 50, vec![]).await.unwrap();
        assert!(!serde_json::to_string(&all_events).unwrap().contains("Underpaid private secret"));

        // 6. Force a storage failure and verify error logs never contain viewer name, message, or payment_id.
        engine
            .db(|s| {
                s.write(|tx| {
                    tx.execute_batch(
                        "CREATE TRIGGER fail_req BEFORE INSERT ON requests BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                    )?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        let fail_payload = json!({
            "provider": "stripe",
            "status": "captured",
            "payment_id": "pi_fail_secret_id",
            "amount_minor": 10_000,
            "digits": 2,
            "currency": "INR",
            "name": "FailViewerName",
            "message": "FailSecretWords",
            "at": crate::now().0,
            "private": true,
            "menu": { "code": "M1", "kind": "ask", "title": "Ask", "amount": 10_000, "currency": "INR" }
        });
        let err =
            async { engine.try_handle_relay_item("tip", &fail_payload).await }.with_subscriber(sub).await.unwrap_err();
        let _ = err;
        for line in logs.lock().unwrap().iter() {
            assert!(!line.contains(viewer_name), "log leaked viewer name: {line}");
            assert!(!line.contains("SecretGameID_42"), "log leaked message: {line}");
            assert!(!line.contains(payment_id), "log leaked payment_id: {line}");
            assert!(!line.contains("FailViewerName"), "error log leaked viewer name: {line}");
            assert!(!line.contains("FailSecretWords"), "error log leaked message: {line}");
            assert!(!line.contains("pi_fail_secret_id"), "error log leaked payment_id: {line}");
        }
        engine.shutdown();
    }

    #[tokio::test]
    async fn sound_items_play_chosen_file_follow_queue_and_fall_back_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        let engine = Engine::start_with(dir.path(), secrets, PlatformApps::default()).await.unwrap();

        let wav = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x44\xac\x00\x00\x88\x58\x01\x00\x02\x00\x10\x00data\x00\x00\x00\x00";
        let usual_media = engine.db(move |s| Ok(repo::media::save(s, "usual.wav", wav).unwrap())).await.unwrap();
        let mut design: ferrocast_core::design::Design =
            serde_json::from_str(include_str!("../../core/fixtures/designs/alert-design.json")).unwrap();
        design.id = "builtin.sparky-peeks".into();
        design.built_in = true;
        design.origin.kind = ferrocast_core::design::OriginKind::BuiltIn;
        if let ferrocast_core::design::DesignContent::Alert(ref mut a) = design.content
            && let Some(tips) = a.events.get_mut(&ferrocast_core::design::EventKey::Tip)
            && let Some(v0) = tips.variations.first_mut()
        {
            v0.look.sound.media_ref = Some(usual_media.id.clone());
            v0.look.sound.volume = 67;
        }
        engine.set_builtin_designs(vec![design]).await;

        let sound_media = engine.db(move |s| Ok(repo::media::save(s, "horn.wav", wav).unwrap())).await.unwrap();
        let sound_id = sound_media.id.clone();

        let mut map = BTreeMap::new();
        map.insert("M2".to_string(), sound_id.clone());
        engine.db(move |s| repo::settings::set(s, super::MENU_SOUNDS_KEY, &map)).await.unwrap();

        let sound_payload = |pid: &str| {
            json!({
                "provider": "razorpay",
                "status": "captured",
                "payment_id": pid,
                "amount_minor": 50_000,
                "digits": 2,
                "currency": "INR",
                "name": "Rohan",
                "message": "loud!",
                "at": crate::now().0,
                "menu": { "code": "M2", "kind": "sound", "title": "Horn", "amount": 50_000, "currency": "INR" }
            })
        };

        // Pause the queue first: sound request is stored as done immediately, alert waits paused in queue.
        engine.queue_pause().await;
        let mut ov_rx = engine.subscribe_overlays();
        engine.try_handle_relay_item("tip", &sound_payload("pay_snd_1")).await.unwrap();

        let row = engine.db(|s| repo::requests::get(s, "razorpay", "pay_snd_1")).await.unwrap().unwrap();
        assert_eq!(row.state, "done");
        assert!(row.done_at.is_some());
        assert_eq!(engine.tip_requests(None, 50).await.unwrap().open_count, 0);

        let q = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let q = engine.queue().await;
                if q.waiting.len() == 1 {
                    return q;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("sound alert entered waiting queue");
        assert!(q.paused);
        assert_eq!(q.waiting[0].alert.sound.as_deref(), Some(sound_id.as_str()));
        assert_eq!(
            q.waiting[0].alert.design.as_ref().and_then(|d| d.look.sound.media_ref.as_deref()),
            Some(sound_id.as_str())
        );
        assert_eq!(q.waiting[0].alert.volume, 67, "volume follows today's design setting");

        // Resuming dispatches the alert with custom sound; missing file later falls back to usual sound.
        engine.queue_resume().await;
        let alert = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let f = ov_rx.recv().await.unwrap();
                let v: Value = serde_json::from_str(&f.text).unwrap();
                if v["type"] == "alert" {
                    return v;
                }
            }
        })
        .await
        .expect("resumed alert fired");
        assert_eq!(alert["data"]["sound"], sound_id);
        assert_eq!(alert["data"]["volume"], 67);
        assert_eq!(alert["data"]["body"], "Horn: loud!");
        engine.queue_skip().await;

        // Muting the queue silences even a menu sound alert cleanly.
        engine.queue_set_muted(true).await;
        engine.try_handle_relay_item("tip", &sound_payload("pay_snd_muted")).await.unwrap();
        let muted_alert = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let f = ov_rx.recv().await.unwrap();
                let v: Value = serde_json::from_str(&f.text).unwrap();
                if v["type"] == "alert" {
                    return v;
                }
            }
        })
        .await
        .expect("muted alert fired");
        assert!(muted_alert["data"]["sound"].is_null(), "muted queue silences menu sound too");
        engine.queue_skip().await;
        engine.queue_set_muted(false).await;

        // Remove the sound file from disk -> next sound request falls back to default alert sound cleanly.
        let (_, disk_path) = engine.db(move |s| repo::media::get(s, &sound_id)).await.unwrap().unwrap();
        std::fs::remove_file(&disk_path).unwrap();
        engine.try_handle_relay_item("tip", &sound_payload("pay_snd_2")).await.unwrap();
        let fallback_alert = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let f = ov_rx.recv().await.unwrap();
                let v: Value = serde_json::from_str(&f.text).unwrap();
                if v["type"] == "alert" {
                    return v;
                }
            }
        })
        .await
        .expect("fallback alert fired");
        assert_eq!(fallback_alert["data"]["sound"].as_str(), Some(usual_media.id.as_str()));

        // Partial refund never alters stream goals or session tip totals.
        let goal = Goal {
            id: "g_tip".into(),
            title: "Mic".into(),
            kind: GoalKind::Tips,
            target: 100_000,
            current: 0,
            currency: Some("INR".into()),
            starts_at: Millis(0),
            ends_at: None,
        };
        engine.save_goal(goal).await.unwrap();
        let pre_inr = engine.session_view().0.tips.into_iter().find(|m| m.currency == "INR").map_or(0, |m| m.minor);
        engine
            .try_handle_relay_item(
                "tip",
                &json!({
                    "provider": "razorpay",
                    "status": "partially_refunded",
                    "payment_id": "pay_snd_1",
                    "refund_id": "rfnd_snd_1",
                    "amount_minor": 10_000,
                    "total_refunded_minor": 10_000,
                    "digits": 2,
                    "currency": "INR",
                    "at": crate::now().0
                }),
            )
            .await
            .unwrap();
        let post_inr = engine.session_view().0.tips.into_iter().find(|m| m.currency == "INR").map_or(0, |m| m.minor);
        assert_eq!(post_inr, pre_inr);
        assert_eq!(engine.goals()[0].current, 0);

        engine.shutdown();
    }

    #[tokio::test]
    async fn relay_withholds_ack_on_storage_error_and_recovers_crash_before_alert() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ws_url = format!("http://{addr}");

        let payload = json!({
            "provider": "stripe",
            "status": "captured",
            "payment_id": "pi_crash_1",
            "amount_minor": 20_000,
            "digits": 2,
            "currency": "INR",
            "name": "CrashTester",
            "message": "game_id_crash",
            "at": 1_700_000_000_000i64,
            "private": true,
            "menu": { "code": "M1", "kind": "ask", "title": "Co-op", "amount": 20_000, "currency": "INR" }
        });

        let acked = Arc::new(Mutex::new(Vec::<i64>::new()));
        let acked_srv = acked.clone();
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let delivered_srv = delivered.clone();
        let payload_srv = payload.clone();
        tokio::spawn(async move {
            // Connection 1 & 2: deliver item 1 until client acks it.
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else { continue };
                let item = json!({ "type": "item", "id": 1, "kind": "tip", "payload": payload_srv });
                let _ = ws.send(Message::text(item.to_string())).await;
                delivered_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // The link also says whether the PC is live: only an ack counts here.
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt)
                        && v["type"] == "ack"
                    {
                        acked_srv.lock().unwrap().push(v["id"].as_i64().unwrap_or(0));
                        break;
                    }
                }
            }
        });

        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        secrets.set("relay-install", "inst1.secret").unwrap();
        let apps = PlatformApps { relay_url: Some(ws_url.clone()), ..Default::default() };
        let engine = Engine::start_with(dir.path(), secrets.clone(), apps).await.unwrap();

        // Storage error while handling item 1: must NOT ack over WS.
        engine
            .db(|s| {
                s.write(|tx| {
                    tx.execute_batch(
                        "CREATE TRIGGER block_req BEFORE INSERT ON requests BEGIN SELECT RAISE(ABORT, 'disk'); END;",
                    )?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        engine.ensure_relay_link();
        // The second delivery means the first one failed and the link came back.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while delivered.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a failed save is delivered again");
        assert!(acked.lock().unwrap().is_empty(), "must never ack when saving request failed");
        // This engine must not be the one that recovers.
        let link = engine.inner.relay_link.lock().unwrap_or_else(|p| p.into_inner()).take().expect("relay link");
        link.abort();
        let _ = link.await;

        // Crash-between-saving-and-alerting simulation: drop trigger, save request directly before alert/ack,
        // shut down engine 1 before alerting, start engine 2 on same store with un-acked WS item.
        engine
            .db(|s| {
                s.write(|tx| {
                    tx.execute_batch("DROP TRIGGER block_req;")?;
                    Ok(())
                })?;
                let req = repo::requests::NewTipRequest {
                    provider: "stripe",
                    payment_id: "pi_crash_1",
                    code: "M1",
                    kind: "ask",
                    title: "Co-op",
                    price: 20_000,
                    currency: "INR",
                    paid: 20_000,
                    viewer: "CrashTester",
                    message: "game_id_crash",
                    done_immediately: false,
                    created_at: 1_700_000_000_000i64,
                };
                repo::requests::insert_captured(s, &req)
            })
            .await
            .unwrap();
        engine.shutdown();

        let apps2 = PlatformApps { relay_url: Some(ws_url), ..Default::default() };
        let engine2 = Engine::start_with(dir.path(), secrets, apps2).await.unwrap();
        engine2.ensure_relay_link();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if !acked.lock().unwrap().is_empty() && !engine2.events(None, 10, vec![]).await.unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("reconnected engine alerts un-acked saved tip and acks relay");

        let evs = engine2.events(None, 10, vec![]).await.unwrap();
        assert_eq!(evs.len(), 1);
        assert!(matches!(&evs[0].kind, EventKind::Tip { status: PaymentStatus::Captured, message: None, .. }));
        assert_eq!(engine2.tip_requests(None, 50).await.unwrap().requests.len(), 1);

        // Saving row must also work even if alert rules are completely disabled.
        for rule in engine2.rules() {
            engine2.delete_rule(&rule.id).await.unwrap();
        }
        engine2
            .try_handle_relay_item(
                "tip",
                &json!({
                    "provider": "stripe",
                    "status": "captured",
                    "payment_id": "pi_no_rule",
                    "amount_minor": 20_000,
                    "digits": 2,
                    "currency": "INR",
                    "name": "NoAlert",
                    "message": "saved anyway",
                    "at": crate::now().0,
                    "private": true,
                    "menu": { "code": "M1", "kind": "ask", "title": "Co-op", "amount": 20_000, "currency": "INR" }
                }),
            )
            .await
            .unwrap();
        assert!(engine2.db(|s| repo::requests::get(s, "stripe", "pi_no_rule")).await.unwrap().is_some());

        // Unknown status and unknown menu kind from a newer server do not fail or crash.
        engine2
            .try_handle_relay_item(
                "tip",
                &json!({ "provider": "stripe", "status": "future_state", "payment_id": "pi_f1" }),
            )
            .await
            .unwrap();
        engine2
            .try_handle_relay_item(
                "tip",
                &json!({
                    "provider": "stripe",
                    "status": "captured",
                    "payment_id": "pi_future_kind",
                    "amount_minor": 500,
                    "digits": 2,
                    "currency": "USD",
                    "name": "Future",
                    "message": "hi",
                    "at": crate::now().0,
                    "menu": { "code": "M9", "kind": "future_kind", "title": "Magic", "amount": 500, "currency": "USD" }
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            engine2.db(|s| repo::requests::get(s, "stripe", "pi_future_kind")).await.unwrap().unwrap().kind,
            "future_kind"
        );

        engine2.shutdown();
    }

    /// A streamer with only a tip page (no account, no Kick, no guests) gets their tips after
    /// the app starts again.
    #[tokio::test]
    async fn the_relay_link_opens_at_start_when_there_is_a_tip_page() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = format!("http://{}", listener.local_addr().unwrap());
        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        secrets.set("relay-install", "inst1.secret").unwrap();
        let start = || {
            let apps = PlatformApps { relay_url: Some(relay.clone()), ..Default::default() };
            Engine::start_with(dir.path(), secrets.clone(), apps)
        };
        let linked = |e: &Engine| e.inner.relay_link.lock().unwrap_or_else(|p| p.into_inner()).is_some();

        let e = start().await.unwrap();
        assert!(!linked(&e), "nothing needs the link yet");
        e.db(|s| repo::settings::set(s, "tips", &json!({ "handle": "nova" }))).await.unwrap();
        e.shutdown();
        drop(e);

        let e = start().await.unwrap();
        assert!(linked(&e), "a tip page needs the link from the start");
        e.shutdown();
    }

    /// A stream sent with only a pasted key has no connected account to say "live".
    #[tokio::test]
    async fn live_now_counts_a_platform_stream_without_a_connected_account() {
        use ferrocast_golive::PushState;
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        let e = Engine::start_with(dir.path(), secrets, PlatformApps::default()).await.unwrap();
        let live = |e: &Engine| e.creator_live_frame(&mut None).unwrap().contains("true");
        let set = |e: &Engine, tx: &tokio::sync::watch::Sender<ferrocast_golive::Health>, state| {
            tx.send_modify(|h| h.state = state);
            live(e)
        };
        let failed = PushState::Failed { attempts: 1, reason: "x".into(), detail: None, refused: true };
        assert!(!live(&e));

        let tx = e.replace_running_health_for_test("twitch", "main", 6000, 1000);
        assert!(live(&e), "sending to Twitch with only a key is live");
        assert!(!set(&e, &tx, PushState::Connecting), "not on air before it connects");
        assert!(!set(&e, &tx, failed), "a refused key is not live");
        assert!(set(&e, &tx, PushState::Live));

        // With the account connected, the platform's own word counts (a private test isn't live).
        let mut view = crate::state::ConnectorView::off();
        view.state = "connected".into();
        e.state_mut().connectors.insert("twitch".into(), view);
        assert!(!live(&e));
    }

    #[tokio::test]
    async fn creator_live_frame_emits_only_on_live_state_changes() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with(
            dir.path(),
            Arc::new(ferrocast_secrets::MemorySecrets::default()),
            PlatformApps::default(),
        )
        .await
        .unwrap();
        let mut sent = None;
        let first: Value = serde_json::from_str(&e.creator_live_frame(&mut sent).unwrap()).unwrap();
        assert_eq!(first, json!({ "type": "live", "live": false }), "a new connection always says where it stands");
        assert_eq!(e.creator_live_frame(&mut sent), None);

        let mut live_rx = e.subscribe_live();
        e.submit(ferrocast_core::event::Event::live(
            ferrocast_core::event::Platform::Twitch,
            None,
            crate::now(),
            ferrocast_core::event::EventKind::StreamOnline { title: Some("Live".into()) },
        ))
        .await
        .unwrap();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(f) = e.creator_live_frame(&mut sent) {
                    return f;
                }
                let _ = live_rx.recv().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&frame).unwrap(), json!({ "type": "live", "live": true }));
        assert_eq!(sent, Some(true));
        assert_eq!(e.creator_live_frame(&mut sent), None);

        e.submit(ferrocast_core::event::Event::live(
            ferrocast_core::event::Platform::Twitch,
            None,
            crate::now(),
            ferrocast_core::event::EventKind::StreamOffline,
        ))
        .await
        .unwrap();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(f) = e.creator_live_frame(&mut sent) {
                    return f;
                }
                let _ = live_rx.recv().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&frame).unwrap(), json!({ "type": "live", "live": false }));
        assert_eq!(sent, Some(false));

        e.shutdown();
    }

    #[tokio::test]
    async fn creator_page_proxy_methods_and_ws_live_frame_reach_relay() {
        use axum::extract::State as AxumState;
        use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
        use axum::response::IntoResponse;
        use axum::routing::{get, post};
        use futures_util::StreamExt;
        use std::sync::Mutex;

        #[derive(Default)]
        struct Fake {
            calls: Vec<(String, Option<Value>)>,
            ws_frames: Vec<Value>,
        }
        let shared = Arc::new(Mutex::new(Fake::default()));
        let notify = Arc::new(tokio::sync::Notify::new());

        async fn installs() -> impl IntoResponse {
            (axum::http::StatusCode::CREATED, axum::Json(json!({ "install_id": "i1", "secret": "s1" })))
        }
        async fn creator_h(
            AxumState((f, _)): AxumState<(Arc<Mutex<Fake>>, Arc<tokio::sync::Notify>)>,
            req: axum::extract::Request,
        ) -> impl IntoResponse {
            let method = req.method().as_str().to_string();
            let bytes = axum::body::to_bytes(req.into_body(), 65536).await.unwrap();
            let body = if bytes.is_empty() { None } else { serde_json::from_slice(&bytes).ok() };
            f.lock().unwrap().calls.push((method.clone(), body.clone()));
            match method.as_str() {
                "GET" => (
                    axum::http::StatusCode::OK,
                    axum::Json(json!({
                        "live": false,
                        "next": { "on": false, "at": null, "title": "" },
                        "work": { "on": false, "text": "", "contact": null },
                        "links": { "on": false, "items": [] }
                    })),
                )
                    .into_response(),
                "PUT" => {
                    if body.as_ref().and_then(|v| v["next"]["title"].as_str()).is_some_and(|t| t == "bad") {
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(
                                json!({ "error": { "code": "invalid", "message": "Next stream title is invalid." } }),
                            ),
                        )
                            .into_response()
                    } else {
                        (axum::http::StatusCode::OK, axum::Json(body.unwrap_or_else(|| json!({})))).into_response()
                    }
                }
                "DELETE" => axum::http::StatusCode::NO_CONTENT.into_response(),
                _ => axum::http::StatusCode::METHOD_NOT_ALLOWED.into_response(),
            }
        }
        async fn link_h(
            ws: WebSocketUpgrade,
            AxumState((f, notify)): AxumState<(Arc<Mutex<Fake>>, Arc<tokio::sync::Notify>)>,
        ) -> impl IntoResponse {
            ws.on_upgrade(move |mut s: WebSocket| async move {
                while let Some(Ok(WsMessage::Text(t))) = s.next().await {
                    if let Ok(v) = serde_json::from_str::<Value>(&t) {
                        f.lock().unwrap().ws_frames.push(v);
                        notify.notify_waiters();
                    }
                }
            })
        }

        let app = axum::Router::new()
            .route("/v1/installs", post(installs))
            .route("/v1/pro/tips/creator", get(creator_h).put(creator_h).delete(creator_h))
            .route("/v1/link", get(link_h))
            .with_state((shared.clone(), notify.clone()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });

        let dir = tempfile::tempdir().unwrap();
        let apps = PlatformApps { relay_url: Some(base), ..Default::default() };
        let e =
            Engine::start_with(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default()), apps).await.unwrap();

        let got = e.tip_creator().await.unwrap();
        assert_eq!(got["live"], false);

        let put = json!({
            "live": true,
            "next": { "on": true, "at": "2026-12-30T20:00:00+05:30", "title": "Finals" },
            "work": { "on": true, "text": "Deals", "contact": "a@b.example" },
            "links": { "on": true, "items": [] }
        });
        assert_eq!(e.save_tip_creator(put.clone()).await.unwrap(), put);

        let err = e.save_tip_creator(json!({ "next": { "on": false, "at": null, "title": "bad" } })).await.unwrap_err();
        assert!(matches!(err, crate::EngineError::Refused { status: 400, .. }));

        e.delete_tip_creator().await.unwrap();

        // Real `/v1/link` sends `live: true` then `live: false` when stream state changes.
        e.ensure_relay_link();
        e.submit(ferrocast_core::event::Event::live(
            ferrocast_core::event::Platform::Twitch,
            None,
            crate::now(),
            ferrocast_core::event::EventKind::StreamOnline { title: Some("Go".into()) },
        ))
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !shared.lock().unwrap().ws_frames.iter().any(|v| v["type"] == "live" && v["live"] == true) {
                notify.notified().await;
            }
        })
        .await
        .unwrap();

        // The connection's first frame also said "not live": only one sent after this counts.
        shared.lock().unwrap().ws_frames.clear();
        e.submit(ferrocast_core::event::Event::live(
            ferrocast_core::event::Platform::Twitch,
            None,
            crate::now(),
            ferrocast_core::event::EventKind::StreamOffline,
        ))
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !shared.lock().unwrap().ws_frames.iter().any(|v| v["type"] == "live" && v["live"] == false) {
                notify.notified().await;
            }
        })
        .await
        .unwrap();

        e.shutdown();
    }
}
