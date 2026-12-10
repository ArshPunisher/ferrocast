//! Designs in the engine: the catalogue, branding rules, Use, test alerts and TTS.

use std::time::Duration;

use ferrocast_core::design::{
    Design, DesignContent, DesignKind, EventKey, OriginKind, SCENE_KEYS, Scene, ThemeContent,
};
use ferrocast_core::event::*;
use ferrocast_core::money::Money;
use ferrocast_core::overlay::{Preset, Widget, WidgetKind};
use serde_json::{Value, json};

use super::*;

async fn engine() -> (Engine, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::start_with_secrets(dir.path(), std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default()))
        .await
        .unwrap();
    (e, dir)
}

pub(crate) fn alert_fixture() -> Design {
    serde_json::from_str(include_str!("../../core/fixtures/designs/alert-design.json")).unwrap()
}

fn scene_fixture() -> Scene {
    let d: Design = serde_json::from_str(include_str!("../../core/fixtures/designs/scene-design.json")).unwrap();
    let DesignContent::Scene(s) = d.content else { unreachable!() };
    s
}

/// A small catalogue: a branded alert design, a branded theme (with its mark), a widget design.
pub(crate) fn catalogue() -> Vec<Design> {
    let mut molten = alert_fixture();
    molten.id = "builtin.molten".into();
    molten.name = "Molten".into();
    molten.built_in = true;
    molten.branded = true;
    molten.origin.kind = OriginKind::BuiltIn;
    let mut theme = molten.clone();
    theme.id = "builtin.forge".into();
    theme.name = "Forge".into();
    let scenes = SCENE_KEYS
        .iter()
        .map(|k| {
            let mut s = scene_fixture();
            s.key = (*k).into();
            s.layers.push(Widget::new(
                "spark",
                WidgetKind::Layer,
                (1840, 1010, 56, 48),
                json!({ "type": "brand", "variant": "mark" }),
            ));
            s
        })
        .collect();
    theme.content = DesignContent::Theme(ThemeContent { scenes, alert_design: Some("builtin.molten".into()) });
    let mut goal = molten.clone();
    goal.id = "builtin.goal-segments".into();
    goal.name = "Segment goal".into();
    goal.content = DesignContent::Widget(ferrocast_core::design::WidgetContent {
        widget: WidgetKind::Goal,
        w: 640,
        h: 96,
        config: json!({ "goal_id": "", "theme": "molten" }),
        style: json!({ "variant": "segments", "accent": "#ffa424", "brand": "corner" }),
    });
    let mut broken = molten.clone();
    broken.id = "builtin.broken".into();
    broken.name = String::new();
    let mut not_builtin_id = molten.clone();
    not_builtin_id.id = "sneaky".into();
    vec![molten, theme, goal, broken, not_builtin_id]
}

async fn with_catalogue() -> (Engine, tempfile::TempDir) {
    let (e, d) = engine().await;
    e.set_builtin_designs(catalogue()).await;
    (e, d)
}

async fn next_alert(rx: &mut tokio::sync::broadcast::Receiver<crate::frames::OverlayFrame>) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let f = tokio::time::timeout_at(deadline, rx.recv()).await.expect("timed out").expect("closed");
        let v: Value = serde_json::from_str(&f.text).unwrap();
        if v["type"] == "alert" {
            return v["data"].clone();
        }
    }
}

fn refusal_code(e: EngineError) -> (u16, &'static str) {
    match e {
        EngineError::Refused { status, code, .. } => (status, code),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn the_catalogue_keeps_only_valid_built_ins_and_lists_them_first() {
    let (e, _d) = with_catalogue().await;
    let ids: Vec<String> = e.builtin_designs().iter().map(|d| d.id.clone()).collect();
    assert_eq!(ids, ["builtin.molten", "builtin.forge", "builtin.goal-segments"], "broken and badly named are skipped");
    let mine = e.create_design(alert_fixture()).await.unwrap();
    let all = e.designs(None).await.unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(all.last().unwrap().id, mine.id);
    assert_eq!(e.designs(Some(DesignKind::Theme)).await.unwrap().len(), 1);
    assert!(matches!(e.design("builtin.nope").await, Err(EngineError::NotFound(_))));
}

fn with_character(id: &str, graphic: &str) -> Design {
    use ferrocast_core::design::{MediaKind, MediaSlot};
    let mut d = alert_fixture();
    d.id = id.into();
    d.name = "Character".into();
    d.built_in = true;
    d.branded = true;
    d.origin.kind = OriginKind::BuiltIn;
    if let DesignContent::Alert(a) = &mut d.content {
        for looks in a.events.values_mut() {
            for v in &mut looks.variations {
                v.look.media = MediaSlot {
                    kind: MediaKind::Graphic,
                    media_ref: None,
                    alt_ref: None,
                    graphic: Some(graphic.into()),
                };
            }
        }
    }
    d
}

#[tokio::test]
async fn built_in_characters_load_and_the_streamers_copy_keeps_the_character() {
    use ferrocast_core::design::GRAPHIC_IDS;
    let (e, _d) = engine().await;
    let mut list: Vec<Design> = GRAPHIC_IDS.iter().map(|g| with_character(&format!("builtin.{g}"), g)).collect();
    list.push(with_character("builtin.bad", "sparky-dances"));
    e.set_builtin_designs(list).await;
    assert_eq!(e.builtin_designs().len(), GRAPHIC_IDS.len(), "an unknown character is skipped, the eight load");

    // Duplicate & customise on Sparky keeps Sparky (owner, 6 Dec), as a new file format.
    let copy = e.duplicate_design("builtin.sparky-reacts", None).await.unwrap();
    assert!(!copy.branded && !copy.built_in);
    assert_eq!(copy.schema, 4);
    let DesignContent::Alert(a) = &copy.content else { unreachable!() };
    assert!(a.uses_graphic());
    assert!(
        a.events.values().flat_map(|l| &l.variations).all(|v| v.look.media.graphic.as_deref() == Some("sparky-reacts"))
    );

    // The copy is editable and saves: another character, or none.
    let mut edit = copy.clone();
    if let DesignContent::Alert(a) = &mut edit.content {
        for looks in a.events.values_mut() {
            for v in &mut looks.variations {
                v.look.media.graphic = Some("spark-buddy".into());
                v.look.anim.in_ms = 555;
            }
        }
    }
    let saved = e.update_design(&copy.id, edit.clone()).await.unwrap();
    let DesignContent::Alert(a) = &saved.content else { unreachable!() };
    assert!(
        a.events
            .values()
            .flat_map(|l| &l.variations)
            .all(|v| v.look.media.graphic.as_deref() == Some("spark-buddy") && v.look.anim.in_ms == 555)
    );

    // A made-up character id is still refused with the field named.
    let mut bad = copy.clone();
    if let DesignContent::Alert(a) = &mut bad.content {
        for looks in a.events.values_mut() {
            for v in &mut looks.variations {
                v.look.media.graphic = Some("sparky-dances".into());
            }
        }
    }
    assert!(
        matches!(e.update_design(&copy.id, bad).await, Err(EngineError::Invalid(m)) if m.contains("media.graphic"))
    );
}

/// The real catalogue the web build writes (`designs/catalog.json`): every design in it must
/// load, none skipped by the engine's own checks. Run it by hand after a web design change:
/// `FERROCAST_CATALOG_FILE=<path> cargo test -p ferrocast-engine --lib real_catalogue -- --ignored`.
#[tokio::test]
#[ignore = "needs FERROCAST_CATALOG_FILE, the web build's designs/catalog.json"]
async fn real_catalogue_loads_whole() {
    use ferrocast_core::design::GRAPHIC_IDS;
    let path = std::env::var("FERROCAST_CATALOG_FILE").expect("FERROCAST_CATALOG_FILE");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let list: Vec<Design> = v["designs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| serde_json::from_value(d.clone()).unwrap_or_else(|e| panic!("{}: {e}", d["id"])))
        .collect();
    let total = list.len();
    let (e, _d) = engine().await;
    e.set_builtin_designs(list).await;
    assert_eq!(e.builtin_designs().len(), total, "a built-in design was skipped as invalid");
    for g in GRAPHIC_IDS {
        assert!(e.builtin_designs().iter().any(|d| d.id == format!("builtin.{g}")), "{g} missing");
    }
}

#[tokio::test]
async fn created_designs_are_always_the_streamers_own() {
    let (e, _d) = with_catalogue().await;
    let mut forged = alert_fixture();
    forged.id = "builtin.molten".into();
    forged.built_in = true;
    forged.branded = true;
    forged.pro = true;
    forged.origin.kind = OriginKind::BuiltIn;
    let mine = e.create_design(forged).await.unwrap();
    assert!(!mine.built_in && !mine.branded && !mine.pro);
    assert_ne!(mine.id, "builtin.molten");
    assert_eq!(mine.origin.kind, OriginKind::Scratch);
    // Edits: built-ins can't change, fields are named, kinds stay.
    let (status, code) = refusal_code(e.update_design("builtin.molten", alert_fixture()).await.unwrap_err());
    assert_eq!((status, code), (409, "built_in"));
    let mut bad = mine.clone();
    bad.name = String::new();
    assert!(matches!(e.update_design(&mine.id, bad).await, Err(EngineError::Invalid(m)) if m.starts_with("name:")));
    let mut theme = e.design("builtin.forge").await.unwrap();
    theme.built_in = false;
    theme.branded = false;
    theme.strip_brand_layers();
    assert!(matches!(e.update_design(&mine.id, theme).await, Err(EngineError::Store(_))));
    let mut branded = mine.clone();
    branded.branded = true;
    assert!(matches!(e.update_design(&mine.id, branded).await, Err(EngineError::Invalid(_))));
    let (status, code) = refusal_code(e.delete_design("builtin.molten").await.unwrap_err());
    assert_eq!((status, code), (409, "built_in"));
}

#[tokio::test]
async fn duplicating_a_built_in_theme_makes_an_unbranded_copy_with_its_own_alert_design() {
    let (e, _d) = with_catalogue().await;
    let copy = e.duplicate_design("builtin.forge", None).await.unwrap();
    assert_eq!(copy.name, "Forge copy");
    assert!(!copy.branded && !copy.built_in);
    assert_eq!(copy.origin.kind, OriginKind::Duplicate);
    let DesignContent::Theme(t) = &copy.content else { unreachable!() };
    assert!(t.scenes.iter().all(|s| !s.layers.iter().any(ferrocast_core::design::is_brand_layer)), "no mark");
    let alert_id = t.alert_design.clone().unwrap();
    assert!(!alert_id.starts_with("builtin."), "the built-in alert design was copied too");
    let alert = e.design(&alert_id).await.unwrap();
    assert!(!alert.branded);
    let named = e.duplicate_design("builtin.molten", Some("  My molten  ")).await.unwrap();
    assert_eq!(named.name, "My molten");
}

#[tokio::test]
async fn the_active_alert_design_dresses_real_and_test_alerts() {
    let (e, _d) = with_catalogue().await;
    assert!(matches!(e.set_active_alert_design(Some("builtin.forge")).await, Err(EngineError::Invalid(_))));
    assert!(matches!(e.set_active_alert_design(Some("missing")).await, Err(EngineError::NotFound(_))));
    let mut rx = e.subscribe_overlays();
    e.test("tip", None).await.unwrap();
    let plain = next_alert(&mut rx).await;
    assert!(plain.get("design").is_none(), "no design picked: alerts look as before");
    e.ack(plain["alert_id"].as_str().unwrap(), ferrocast_core::queue::AckPhase::Finished).await;

    e.set_active_alert_design(Some("builtin.molten")).await.unwrap();
    e.test("tip", None).await.unwrap();
    let a = next_alert(&mut rx).await;
    assert_eq!(a["layout"], "design");
    assert_eq!(a["design"]["design_id"], "builtin.molten");
    assert_eq!(a["design"]["branded"], true);
    assert_eq!(a["design"]["event_key"], "tip");
    assert!(a["title"].as_str().unwrap().ends_with(" tipped ₹500!"), "{}", a["title"]);
    assert_eq!(a["design"]["title_parts"][0]["hl"], true);
    let (status, code) = refusal_code(e.delete_design("builtin.molten").await.unwrap_err());
    assert_eq!((status, code), (409, "built_in"));
    e.ack(a["alert_id"].as_str().unwrap(), ferrocast_core::queue::AckPhase::Finished).await;

    // The designer's test uses the design being edited and the amount asked for.
    let mine = e.create_design(alert_fixture()).await.unwrap();
    let opts = crate::TestOptions { design_id: Some(mine.id.clone()), amount: Some(2500.0) };
    e.test_with("tip", None, opts).await.unwrap();
    let t = next_alert(&mut rx).await;
    assert_eq!(t["design"]["design_id"], mine.id.as_str());
    assert_eq!(t["design"]["branded"], false);
    assert_eq!(t["design"]["variation_id"], "tip-big", "₹2,500 picks the big-tip look");
    assert!(t["title"].as_str().unwrap().contains("2,500"), "{}", t["title"]);
    let bad = crate::TestOptions { design_id: None, amount: Some(-3.0) };
    assert!(matches!(e.test_with("tip", None, bad).await, Err(EngineError::Invalid(m)) if m.starts_with("amount:")));
    let none = crate::TestOptions { design_id: None, amount: Some(3.0) };
    assert!(matches!(e.test_with("follow", None, none).await, Err(EngineError::Invalid(_))));
    let theme = crate::TestOptions { design_id: Some("builtin.forge".into()), amount: None };
    assert!(matches!(e.test_with("tip", None, theme).await, Err(EngineError::Invalid(_))));

    // The active design can't be deleted out from under the alerts.
    e.set_active_alert_design(Some(&mine.id)).await.unwrap();
    let (status, code) = refusal_code(e.delete_design(&mine.id).await.unwrap_err());
    assert_eq!((status, code), (409, "in_use"));
    e.set_active_alert_design(None).await.unwrap();
    e.delete_design(&mine.id).await.unwrap();
}

#[tokio::test]
async fn the_design_decides_whether_tts_reads_on_top_of_the_policy() {
    let (e, _d) = with_catalogue().await;
    let mut tts = e.tts_policy();
    tts.enabled = true;
    e.save_tts(tts).await.unwrap();
    e.queue_pause().await;
    let mut quiet = alert_fixture();
    if let DesignContent::Alert(a) = &mut quiet.content {
        for v in a.events.values_mut().flat_map(|l| &mut l.variations) {
            v.look.tts.enabled = false;
        }
    }
    let quiet = e.create_design(quiet).await.unwrap();
    let sc = |id: &str| {
        Event::live(
            Platform::Tips,
            Some(id.into()),
            Millis(0),
            EventKind::Tip {
                actor: Actor::named(Platform::Tips, "Ravi"),
                money: Money::new(50_000, "INR"),
                message: Some("read this out".into()),
                provider: TipProvider::Razorpay,
                payment_ref: id.into(),
                status: PaymentStatus::Captured,
            },
        )
    };
    e.set_active_alert_design(Some(&quiet.id)).await.unwrap();
    e.ingest(sc("t-1")).await;
    assert!(e.queue().await.waiting.last().unwrap().alert.tts_text.is_none(), "the design keeps it quiet");
    let mut loud = alert_fixture();
    if let DesignContent::Alert(a) = &mut loud.content {
        for v in a.events.values_mut().flat_map(|l| &mut l.variations) {
            v.look.tts = ferrocast_core::design::Tts { enabled: true, min_amount: 100.0 };
        }
    }
    let loud = e.create_design(loud).await.unwrap();
    e.set_active_alert_design(Some(&loud.id)).await.unwrap();
    e.ingest(sc("t-2")).await;
    let text = e.queue().await.waiting.last().unwrap().alert.tts_text.clone();
    assert!(text.as_deref().is_some_and(|t| t.ends_with("read this out")), "{text:?}");
}

#[tokio::test]
async fn using_a_theme_makes_an_overlay_per_scene_that_keeps_the_mark() {
    let (e, _d) = with_catalogue().await;
    let r = e.use_design("builtin.forge", UseRequest::default()).await.unwrap();
    assert_eq!(r.overlays.len(), SCENE_KEYS.len(), "one per screen");
    assert_eq!(r.alert_design.as_deref(), Some("builtin.molten"), "the theme's alerts come along");
    let o = e.overlay(&r.overlays[0].id).await.unwrap();
    assert_eq!(o.design.as_ref().unwrap().id, "builtin.forge");
    assert!(o.design.as_ref().unwrap().branded);
    assert!(o.has_brand_layer());
    assert!(r.overlays[0].name.contains("Forge"), "{}", r.overlays[0].name);
    // The mark can't be edited away; moving everything else is fine.
    let mut edited = o.clone();
    edited.widgets.retain(|w| !ferrocast_core::design::is_brand_layer(w));
    let (status, code) = refusal_code(e.update_overlay(edited).await.unwrap_err());
    assert_eq!((status, code), (409, "branding"));
    let mut hidden = o.clone();
    for w in &mut hidden.widgets {
        if ferrocast_core::design::is_brand_layer(w) {
            w.hidden = true;
        }
    }
    assert!(e.update_overlay(hidden).await.is_err(), "hiding it counts as removing it");
    let mut moved = o.clone();
    moved.widgets[1].x += 10;
    e.update_overlay(moved).await.unwrap();

    // One scene onto an existing overlay keeps its URL; without alert_style the alerts stay.
    e.set_active_alert_design(None).await.unwrap();
    let mine = e.create_overlay("Mine", Preset::Starter).await.unwrap();
    let req = UseRequest { overlay_id: Some(mine.id.clone()), scenes: vec!["brb".into()], alert_style: Some(false) };
    let r = e.use_design("builtin.forge", req).await.unwrap();
    assert_eq!(r.overlays[0].url, mine.url, "OBS keeps working");
    assert_eq!(r.alert_design, None);
    let req = UseRequest { overlay_id: Some(mine.id.clone()), scenes: vec![], alert_style: None };
    assert!(matches!(e.use_design("builtin.forge", req).await, Err(EngineError::Invalid(_))), "one scene only");
    let req = UseRequest { overlay_id: None, scenes: vec!["lobby".into()], alert_style: None };
    assert!(matches!(e.use_design("builtin.forge", req).await, Err(EngineError::Invalid(_))));

    // An unbranded copy carries no mark and can be edited freely.
    let copy = e.duplicate_design("builtin.forge", None).await.unwrap();
    let r = e.use_design(&copy.id, UseRequest { scenes: vec!["ending".into()], ..Default::default() }).await.unwrap();
    let o = e.overlay(&r.overlays[0].id).await.unwrap();
    assert!(!o.has_brand_layer());
    assert!(!o.design.unwrap().branded);
}

#[tokio::test]
async fn widget_designs_add_a_styled_widget_that_keeps_a_built_ins_mark() {
    let (e, _d) = with_catalogue().await;
    assert!(matches!(
        e.use_design("builtin.goal-segments", UseRequest::default()).await,
        Err(EngineError::Invalid(m)) if m.starts_with("overlay_id:")
    ));
    let o = e.create_overlay("Main", Preset::Blank).await.unwrap();
    let req = UseRequest { overlay_id: Some(o.id.clone()), ..Default::default() };
    let r = e.use_design("builtin.goal-segments", req.clone()).await.unwrap();
    let w = &r.overlays[0].widgets[0];
    assert_eq!(w.kind, WidgetKind::Goal);
    assert_eq!(w.config["style"]["variant"], "segments");
    assert_eq!(w.config["branded"], true);
    assert_eq!((w.w, w.h), (640, 96));
    let again = e.use_design("builtin.goal-segments", req).await.unwrap();
    assert_ne!(again.overlays[0].widgets[1].id, w.id, "ids never clash");
    let mut stripped = e.overlay(&o.id).await.unwrap();
    stripped.widgets[0].config["branded"] = json!(false);
    let (status, code) = refusal_code(e.update_overlay(stripped).await.unwrap_err());
    assert_eq!((status, code), (409, "branding"));
}

#[tokio::test]
async fn the_overlay_test_preview_uses_the_active_design() {
    let (e, _d) = with_catalogue().await;
    e.set_active_alert_design(Some("builtin.molten")).await.unwrap();
    let alert = (0..6).find_map(|n| e.preview(n).1).unwrap();
    assert_eq!(alert.layout, "design");
    assert!(alert.design.unwrap().branded);
}

#[tokio::test]
async fn design_files_round_trip_through_the_engine_and_refuse_built_ins() {
    let (e, d) = with_catalogue().await;
    let out = d.path().join("x.ferrodesign");
    let (status, code) = refusal_code(e.export_design("builtin.molten", &out).await.unwrap_err());
    assert_eq!((status, code), (409, "built_in"));
    let copy = e.duplicate_design("builtin.forge", None).await.unwrap();
    let m = e.export_design(&copy.id, &out).await.unwrap();
    assert_eq!(m.designs, 2, "the theme takes its own alert design along");
    let r = e.import_design_file(&out).await.unwrap();
    assert_eq!(r.designs.len(), 2);
    assert!(r.designs.iter().all(|x| x.origin.kind == OriginKind::Import && !x.branded));
    let junk = d.path().join("junk.ferrodesign");
    std::fs::write(&junk, b"not a zip").unwrap();
    let (status, code) = refusal_code(e.import_design_file(&junk).await.unwrap_err());
    assert_eq!((status, code), (415, "bad_design_file"));
    assert_eq!(e.designs_using_media("nothing").await.unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn a_reload_keeps_the_active_design() {
    let (e, _d) = with_catalogue().await;
    e.set_active_alert_design(Some("builtin.molten")).await.unwrap();
    e.reload().await.unwrap();
    assert_eq!(e.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.molten"));
}

#[tokio::test]
async fn reimporting_a_theme_screen_gives_unique_numbered_overlay_names() {
    let (e, _d) = with_catalogue().await;
    let first = e
        .use_design("builtin.forge", UseRequest { scenes: vec!["in_game".into()], ..Default::default() })
        .await
        .unwrap();
    let second = e
        .use_design("builtin.forge", UseRequest { scenes: vec!["in_game".into()], ..Default::default() })
        .await
        .unwrap();
    assert_eq!(first.overlays[0].name, "Be right back (Forge)");
    assert_eq!(second.overlays[0].name, "Be right back (Forge) 2");

    // Case-insensitive collision with " 3" is skipped, picking " 4" once " 2" is freed.
    let mut renamed = e.overlay(&second.overlays[0].id).await.unwrap();
    renamed.name = "be right back (forge) 3".into();
    e.update_overlay(renamed).await.unwrap();
    let third = e
        .use_design("builtin.forge", UseRequest { scenes: vec!["in_game".into()], ..Default::default() })
        .await
        .unwrap();
    let fourth = e
        .use_design("builtin.forge", UseRequest { scenes: vec!["in_game".into()], ..Default::default() })
        .await
        .unwrap();
    assert_eq!(third.overlays[0].name, "Be right back (Forge) 2");
    assert_eq!(fourth.overlays[0].name, "Be right back (Forge) 4");

    // Names near the 60-character limit still leave room for the numbered suffix.
    let long_base = "X".repeat(60);
    e.create_overlay(&long_base, Preset::Blank).await.unwrap();
    let d = e.design("builtin.forge").await.unwrap();
    let DesignContent::Theme(t) = &d.content else { unreachable!() };
    let numbered = e.place_scene(&d, &t.scenes[0], &long_base, None).await.unwrap();
    assert_eq!(numbered.name.chars().count(), 60);
    assert!(numbered.name.ends_with(" 2"), "got {}", numbered.name);
}

#[tokio::test]
async fn update_design_if_holds_config_lock_across_save_and_overlay_refresh() {
    let (e, _d) = engine().await;
    let mut scene_design = alert_fixture();
    scene_design.id = "scene-1".into();
    scene_design.name = "Initial Scene".into();
    scene_design.content = DesignContent::Scene(scene_fixture());
    let created = e.create_design(scene_design).await.unwrap();
    let used = e.use_design(&created.id, UseRequest::default()).await.unwrap();
    let overlay_id = used.overlays[0].id.clone();

    let mut edited = created.clone();
    edited.name = "Updated Scene".into();
    let DesignContent::Scene(ref mut s) = edited.content else { unreachable!() };
    s.name = "Updated Scene Canvas".into();
    s.layers[1].config["text"] = json!("Back soon");

    let guard = e.config_lock().await;
    let e_bg = e.clone();
    let id_bg = created.id.clone();
    let base = created.updated_at;
    let mut handle = tokio::spawn(async move { e_bg.update_design_if(&id_bg, edited, Some(base)).await });

    assert!(tokio::time::timeout(Duration::from_millis(50), &mut handle).await.is_err());
    assert_eq!(e.design(&created.id).await.unwrap().name, "Initial Scene");

    drop(guard);
    let saved = handle.await.unwrap().unwrap();
    assert_eq!(saved.name, "Updated Scene");
    assert_eq!(e.overlay(&overlay_id).await.unwrap().widgets[1].config["text"], "Back soon");
}

#[tokio::test]
async fn a_new_install_plays_alerts_with_sparky_peeks_and_a_choice_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = || std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default());
    let e = Engine::start_with_secrets(dir.path(), secrets()).await.unwrap();
    assert_eq!(e.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
    // The app loads its built-ins after start: the design in use is picked up then.
    e.set_builtin_designs(vec![with_character("builtin.sparky-peeks", "sparky-peeks")]).await;
    assert_eq!(e.state_mut().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
    // "The rules' own look" is a choice: it stays after a restart.
    e.set_active_alert_design(None).await.unwrap();
    drop(e);
    let e = Engine::start_with_secrets(dir.path(), secrets()).await.unwrap();
    assert_eq!(e.active_alert_design().await.unwrap(), None);
}

/// 6 Dec: the generic icon-tile built-in alert designs were removed. A config written by an older
/// app can still name one of them (the design in use, or the alert design of a theme the streamer
/// copied): it plays Sparky peeks instead, and nothing is rewritten.
#[tokio::test]
async fn an_alert_design_that_was_removed_plays_sparky_peeks() {
    let (e, _d) = engine().await;
    e.set_builtin_designs(vec![
        with_character("builtin.sparky-peeks", "sparky-peeks"),
        with_character("builtin.sparky-cheers", "sparky-cheers"),
    ])
    .await;
    // Old config: the stored choice is a removed built-in.
    e.db(|s| repo::designs::set_active_alert(s, Some("builtin.molten-plate"))).await.unwrap();
    assert_eq!(e.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
    e.refresh_active_design().await;
    assert_eq!(e.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
    // The stored value is left alone: an app that still ships the design reads it as it was.
    let raw = e.db(repo::designs::active_alert).await.unwrap();
    assert_eq!(raw.as_deref(), Some("builtin.molten-plate"));

    // A design that is still there is never mapped.
    e.db(|s| repo::designs::set_active_alert(s, Some("builtin.sparky-cheers"))).await.unwrap();
    assert_eq!(e.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-cheers"));
    // The streamer's own designs and "the rules' own look" (none) are never mapped either.
    e.db(|s| repo::designs::set_active_alert(s, None)).await.unwrap();
    assert_eq!(e.active_alert_design().await.unwrap(), None);
}

#[tokio::test]
async fn a_built_in_choice_is_kept_until_the_catalogue_has_loaded() {
    // The app loads its built-ins after start: before that every built-in id is "unknown" and
    // must not be mapped to the default.
    let (e, _d) = engine().await;
    e.db(|s| repo::designs::set_active_alert(s, Some("builtin.sparky-cheers"))).await.unwrap();
    assert_eq!(e.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-cheers"));
}

#[tokio::test]
async fn using_a_theme_whose_alert_design_was_removed_picks_sparky_peeks() {
    let (e, _d) = with_catalogue().await;
    let mut list = catalogue();
    list.push(with_character("builtin.sparky-peeks", "sparky-peeks"));
    list.push(with_character("builtin.sparky-cheers", "sparky-cheers"));
    e.set_builtin_designs(list).await;
    e.set_active_alert_design(Some("builtin.sparky-cheers")).await.unwrap();
    // A copy the streamer made earlier still names a design that is gone.
    let mut copy = e.duplicate_design("builtin.forge", None).await.unwrap();
    if let DesignContent::Theme(t) = &mut copy.content {
        t.alert_design = Some("builtin.molten-plate".into());
    }
    let saved = e.update_design(&copy.id.clone(), copy).await.unwrap();
    let used = e.use_design(&saved.id, UseRequest::default()).await.unwrap();
    assert_eq!(used.alert_design.as_deref(), Some("builtin.sparky-peeks"));
}

#[tokio::test]
async fn duplicate_design_records_and_preserves_origin_source() {
    let (e, _d) = with_catalogue().await;
    let copy1 = e.duplicate_design("builtin.molten", None).await.unwrap();
    assert_eq!(copy1.origin.source.as_deref(), Some("builtin.molten"));
    assert_eq!(copy1.origin.from.as_deref(), Some("Molten"));

    let copy2 = e.duplicate_design(&copy1.id, Some("Copy Two")).await.unwrap();
    assert_eq!(copy2.origin.source.as_deref(), Some("builtin.molten"));
    assert_eq!(copy2.origin.from.as_deref(), Some("Molten copy"));

    let theme_copy = e.duplicate_design("builtin.forge", None).await.unwrap();
    assert_eq!(theme_copy.origin.source.as_deref(), Some("builtin.forge"));
    let DesignContent::Theme(t) = &theme_copy.content else { unreachable!() };
    let nested_alert = e.design(t.alert_design.as_deref().unwrap()).await.unwrap();
    assert_eq!(nested_alert.origin.source.as_deref(), Some("builtin.molten"));

    let scratch = e.create_design(alert_fixture()).await.unwrap();
    assert!(scratch.origin.source.is_none());
    let scratch_copy = e.duplicate_design(&scratch.id, None).await.unwrap();
    assert!(scratch_copy.origin.source.is_none());
}

#[tokio::test]
async fn soft_removed_active_builtin_alert_stays_pinned_while_hidden_from_designs() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = || std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default());
    let peeks = with_character("builtin.sparky-peeks", "sparky-peeks");
    let burst = with_character("builtin.spark-burst", "spark-burst");

    let e = Engine::start_with_secrets(dir.path(), secrets()).await.unwrap();
    e.set_builtin_designs(vec![peeks.clone(), burst.clone()]).await;
    e.set_active_alert_design(Some("builtin.spark-burst")).await.unwrap();

    // Soft-remove builtin.spark-burst (dropped from catalog items, not in pulled).
    e.apply_catalog_snapshot(vec![peeks.clone()], Vec::new()).await;
    let listed: Vec<String> = e.designs(None).await.unwrap().into_iter().map(|d| d.id).collect();
    assert_eq!(listed, vec!["builtin.sparky-peeks"]);

    // Pinned active alert keeps serving and playing unchanged.
    assert_eq!(e.active_alert_design().await.unwrap().as_deref(), Some("builtin.spark-burst"));
    assert_eq!(e.design("builtin.spark-burst").await.unwrap().id, "builtin.spark-burst");
    assert_eq!(e.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.spark-burst"));

    // Survives an engine restart even when only Sparky peeks is in the catalog.
    e.shutdown();
    drop(e);
    let e2 = Engine::start_with_secrets(dir.path(), secrets()).await.unwrap();
    e2.set_builtin_designs(vec![peeks.clone()]).await;
    e2.apply_catalog_snapshot(vec![peeks.clone()], Vec::new()).await;
    assert_eq!(e2.active_alert_design().await.unwrap().as_deref(), Some("builtin.spark-burst"));
    assert_eq!(e2.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.spark-burst"));

    // Selecting another alert clears the pinned snapshot.
    e2.set_active_alert_design(Some("builtin.sparky-peeks")).await.unwrap();
    assert!(matches!(e2.design("builtin.spark-burst").await, Err(EngineError::NotFound(_))));

    // Pre-4.2 upgrade path: stored active alert in DB without pinned_builtin_alert yet is
    // snapshotted from old_builtins before the new catalog drops it.
    e2.set_builtin_designs(vec![peeks.clone(), burst.clone()]).await;
    e2.db(|s| repo::designs::set_active_alert(s, Some("builtin.spark-burst"))).await.unwrap();
    e2.apply_catalog_snapshot(vec![peeks], Vec::new()).await;
    assert_eq!(e2.active_alert_design().await.unwrap().as_deref(), Some("builtin.spark-burst"));
    assert_eq!(e2.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.spark-burst"));
    e2.shutdown();
}

#[tokio::test]
async fn saved_user_design_with_disallowed_css_still_loads_and_drops_css_on_render() {
    let (e, _d) = engine().await;
    let mut builtin_plain = alert_fixture();
    builtin_plain.id = "builtin.plain-css".into();
    builtin_plain.built_in = true;
    builtin_plain.branded = true;
    builtin_plain.origin.kind = OriginKind::BuiltIn;
    if let DesignContent::Alert(ref mut a) = builtin_plain.content {
        a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.css =
            "/* v4.1 */ .fa-text::before{content:\"PLAY \\25B6\\00a0\\00a0SP 00:00:12\"}".into();
    }
    e.set_builtin_designs(vec![builtin_plain]).await;
    let bi = e.design("builtin.plain-css").await.unwrap();
    if let DesignContent::Alert(ref a) = bi.content {
        assert_eq!(
            a.events[&EventKey::Tip].variations[0].look.css,
            " .fa-text::before{content:\"PLAY ▶\u{00a0}\u{00a0}SP 00:00:12\"}"
        );
    }

    // Creating a design canonicalizes and stores canonical CSS (never raw comments/escapes).
    let mut create_req = alert_fixture();
    if let DesignContent::Alert(ref mut a) = create_req.content {
        a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.css =
            ".fa-text::before{content:\"L\\A I\\A V\\A E\"}".into();
    }
    let created = e.create_design(create_req).await.unwrap();
    if let DesignContent::Alert(ref a) = e.design(&created.id).await.unwrap().content {
        assert_eq!(a.events[&EventKey::Tip].variations[0].look.css, ".fa-text::before{content:\"L\\A I\\A V\\A E\"}");
    }

    // Legacy saved 4.0/4.1 design with comments & escapes in DB renders cleanly with CSS kept (canonicalized).
    let mine = e.create_design(alert_fixture()).await.unwrap();
    let mut legacy_canon = mine.clone();
    if let DesignContent::Alert(ref mut a) = legacy_canon.content {
        a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.css =
            "/* saved */ .fa-plate { content: '\\2022'; }".into();
    }
    let id = legacy_canon.id.clone();
    let json_data = serde_json::to_string(&legacy_canon).unwrap();
    e.db(move |s| {
        s.write(|tx| {
            tx.execute("UPDATE designs SET data = ?2 WHERE id = ?1", [&id, &json_data])?;
            Ok(())
        })
    })
    .await
    .unwrap();
    e.set_active_alert_design(Some(&mine.id)).await.unwrap();
    let mut rx = e.subscribe_overlays();
    e.test("tip", None).await.unwrap();
    let rendered_canon = next_alert(&mut rx).await;
    assert_eq!(rendered_canon["css"], " .fa-plate { content: '•'; }");
    assert_eq!(rendered_canon["design"]["look"]["css"], " .fa-plate { content: '•'; }");

    // Truly unsafe saved user design (e.g., escaped external URL) still loads and drops only CSS on render.
    let (e2, _d2) = engine().await;
    let mine_bad = e2.create_design(alert_fixture()).await.unwrap();
    let mut legacy_bad = mine_bad.clone();
    if let DesignContent::Alert(ref mut a) = legacy_bad.content {
        a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.css =
            ".fa-plate { background: u\\72l(https://evil.test/p.png); }".into();
    }
    let bad_id = legacy_bad.id.clone();
    let bad_json = serde_json::to_string(&legacy_bad).unwrap();
    e2.db(move |s| {
        s.write(|tx| {
            tx.execute("UPDATE designs SET data = ?2 WHERE id = ?1", [&bad_id, &bad_json])?;
            Ok(())
        })
    })
    .await
    .unwrap();

    let listed = e2.designs(None).await.unwrap();
    assert!(listed.iter().any(|d| d.id == mine_bad.id));
    let loaded = e2.design(&mine_bad.id).await.unwrap();
    assert!(matches!(
        &loaded.content,
        DesignContent::Alert(a) if a.events[&EventKey::Tip].variations[0].look.css.contains("u\\72l")
    ));
    e2.set_active_alert_design(Some(&mine_bad.id)).await.unwrap();
    let mut rx2 = e2.subscribe_overlays();
    e2.test("tip", None).await.unwrap();
    let rendered = next_alert(&mut rx2).await;
    assert_eq!(rendered["css"], "");
    assert_eq!(rendered["design"]["look"]["css"], "");
}
