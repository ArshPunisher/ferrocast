//! Auto-frame worker on our engine: for each source with `ferrocast_auto_frame` enabled, a
//! background thread snapshots a small copy at ~8 Hz, detects faces off the render thread,
//! runs [`AutoFrameTracker`], and pushes live crop rectangles into `ferrocore::engine::Engine`
//! without reloading the scene graph.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::face_track::{AutoFrameConfig, AutoFrameTracker, FaceDetector};
use crate::own::Shared;
use crate::{Kind, OptionInfo};

/// ~8 Hz face detection cadence (every 125 ms), off the GPU render thread.
const EVERY: Duration = Duration::from_millis(125);

/// One active Auto-frame filter target on a source.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AutoFrameTarget {
    /// `None` for source-level filter (shared across scenes & clones); `Some((scene, item_id))`
    /// for an item-level override (`ferrocast_filters`).
    pub scene_item: Option<(String, i64)>,
    /// Ordinal among enabled `ferrocast_auto_frame` filters on this source/item.
    pub filter_index: usize,
    pub filter_name: String,
    pub config: AutoFrameConfig,
}

/// Filter kind descriptor for `ferrocast_auto_frame` (ready for `kinds.rs` registration).
#[allow(dead_code)]
#[must_use]
pub(crate) fn kind() -> Kind {
    Kind { id: "ferrocast_auto_frame".into(), name: "Auto-frame".into() }
}

/// Default settings JSON for `ferrocast_auto_frame`.
#[must_use]
pub(crate) fn defaults() -> Value {
    let d = AutoFrameConfig::default();
    json!({
        "zoom": 1.35_f64,
        "speed": 0.25_f64,
        "headroom": 0.08_f64,
        "deadzone": 0.04_f64,
        "multi_person": d.multi_person,
    })
}

/// Form options for `ferrocast_auto_frame` (`Zoom`, `Tracking speed`, `Headroom`, `Deadzone`, `Frame two people`).
#[must_use]
pub(crate) fn options() -> Vec<OptionInfo> {
    let opt =
        |key: &str, label: &str, min: f64, max: f64, step: f64, suffix: &str, default: f64, help: &str| OptionInfo {
            key: key.into(),
            label: label.into(),
            kind: "float",
            help: help.into(),
            visible: true,
            enabled: true,
            min: Some(min),
            max: Some(max),
            step: Some(step),
            slider: true,
            suffix: suffix.into(),
            choices: Vec::new(),
            values: Vec::new(),
            group: Vec::new(),
            checkable: false,
            path: "",
            filter: String::new(),
            text_type: "",
            monospace: false,
            shown_when: None,
            default: Some(json!(default)),
        };
    let d = AutoFrameConfig::default();
    vec![
        opt("zoom", "Zoom", 1.0, 2.0, 0.05, "x", 1.35, "How tightly the frame zooms in on your face."),
        opt("speed", "Tracking speed", 0.05, 1.0, 0.05, "", 0.25, "How quickly the camera follows you."),
        opt("headroom", "Headroom", -0.2, 0.2, 0.01, "", 0.08, "Space kept above your head."),
        opt("deadzone", "Deadzone", 0.0, 0.25, 0.01, "", 0.04, "Small head movements ignored to keep the shot steady."),
        OptionInfo {
            key: "multi_person".into(),
            label: "Frame two people".into(),
            kind: "bool",
            help: "Widen smoothly when a second person joins the shot.".into(),
            visible: true,
            enabled: true,
            min: None,
            max: None,
            step: None,
            slider: false,
            suffix: String::new(),
            choices: Vec::new(),
            values: Vec::new(),
            group: Vec::new(),
            checkable: false,
            path: "",
            filter: String::new(),
            text_type: "",
            monospace: false,
            shown_when: None,
            default: Some(json!(d.multi_person)),
        },
    ]
}

/// Parses an [`AutoFrameConfig`] from filter settings JSON.
#[must_use]
pub(crate) fn config_from(settings: &Value) -> AutoFrameConfig {
    let d = AutoFrameConfig::default();
    let get = |k: &str, fallback: f32| {
        settings.get(k).and_then(Value::as_f64).filter(|v| v.is_finite()).map_or(fallback, |v| v as f32)
    };
    AutoFrameConfig {
        zoom: get("zoom", d.zoom),
        speed: get("speed", d.speed),
        headroom: get("headroom", d.headroom),
        deadzone: get("deadzone", d.deadzone),
        multi_person: settings.get("multi_person").and_then(Value::as_bool).unwrap_or(d.multi_person),
    }
    .sanitized()
}

/// Computes which sources currently have active `ferrocast_auto_frame` filters and their targets,
/// matching `cutout_plan`'s visibility, override, clone, and Studio Mode rules.
pub(crate) fn auto_frame_plan(sources: &[Value], doc: &Value) -> BTreeMap<String, Vec<AutoFrameTarget>> {
    let mut want: BTreeMap<String, Vec<AutoFrameTarget>> = BTreeMap::new();
    let mut shared_users: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut clone_users: Vec<(String, String)> = Vec::new();
    let mut containers: Vec<(String, Vec<Value>)> = Vec::new();

    fn name_of(v: &Value) -> &str {
        v.get("name").and_then(Value::as_str).unwrap_or_default()
    }
    fn kind_of(v: &Value) -> &str {
        v.get("versioned_id").or_else(|| v.get("id")).and_then(Value::as_str).unwrap_or_default()
    }
    let is_active =
        |f: &Value| kind_of(f) == "ferrocast_auto_frame" && f.get("enabled").and_then(Value::as_bool) != Some(false);

    for s in sources {
        let kind = kind_of(s);
        if matches!(kind, "scene" | "group") {
            let items = s.pointer("/settings/items").and_then(Value::as_array).cloned().unwrap_or_default();
            containers.push((name_of(s).to_string(), items));
        } else if matches!(kind, "ferrocast_clone" | "source-clone")
            && s.pointer("/settings/filters").and_then(Value::as_bool) != Some(false)
            && let Some(target) = s.pointer("/settings/clone").and_then(Value::as_str)
        {
            clone_users.push((name_of(s).to_string(), target.to_string()));
        }
    }
    for k in ["program_copy", "program_prev"] {
        let c = &doc["ferrocast"][k];
        if let (Some(private), Some(items)) = (c["private"].as_str(), c["items"].as_array())
            && crate::stage::PROGRAM_COPY.contains(&private)
        {
            containers.push((private.to_string(), items.clone()));
        }
    }
    for (container, items) in &containers {
        for it in items {
            if it.get("visible").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let src_name = name_of(it).to_string();
            if let Some(ov) = it.get("ferrocast_filters").and_then(Value::as_array) {
                let item_id = it.get("id").and_then(Value::as_i64).unwrap_or(0);
                for (filter_index, f) in ov.iter().filter(|f| is_active(f)).enumerate() {
                    let entry = want.entry(src_name.clone()).or_default();
                    let target = AutoFrameTarget {
                        scene_item: Some((container.clone(), item_id)),
                        filter_index,
                        filter_name: name_of(f).to_string(),
                        config: config_from(f.get("settings").unwrap_or(&Value::Null)),
                    };
                    if !entry.contains(&target) {
                        entry.push(target);
                    }
                }
            } else {
                shared_users.insert(src_name);
            }
        }
    }
    loop {
        let mut changed = false;
        for (clone_name, target) in &clone_users {
            if shared_users.contains(clone_name) && shared_users.insert(target.clone()) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for s in sources {
        if matches!(kind_of(s), "scene" | "group") {
            continue;
        }
        let source = name_of(s).to_string();
        if !shared_users.contains(&source) {
            continue;
        }
        for (filter_index, f) in
            s.get("filters").and_then(Value::as_array).into_iter().flatten().filter(|f| is_active(f)).enumerate()
        {
            let entry = want.entry(source.clone()).or_default();
            let target = AutoFrameTarget {
                scene_item: None,
                filter_index,
                filter_name: name_of(f).to_string(),
                config: config_from(f.get("settings").unwrap_or(&Value::Null)),
            };
            if !entry.contains(&target) {
                entry.push(target);
            }
        }
    }
    want
}

fn ask_size(w: u32, h: u32) -> (u32, u32) {
    let sw = 320.min(w.max(1));
    (sw, ((u64::from(h) * u64::from(sw)) / u64::from(w.max(1))).max(1) as u32)
}

/// One Auto-frame worker thread per tracked source. Dropping stops its thread.
#[derive(Debug)]
pub(crate) struct AutoFrameWorker {
    engine: Weak<Shared>,
    stop: Arc<AtomicBool>,
    targets: Arc<Mutex<Vec<AutoFrameTarget>>>,
    thread: Option<JoinHandle<()>>,
}

impl AutoFrameWorker {
    pub(crate) fn start(engine: Weak<Shared>, source: String, targets: Vec<AutoFrameTarget>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let targets = Arc::new(Mutex::new(targets));
        let thread = {
            let (stop, engine, targets) = (stop.clone(), engine.clone(), targets.clone());
            std::thread::Builder::new()
                .name("ferrocast-auto-frame".into())
                .spawn(move || run(&engine, &source, &targets, &stop))
                .ok()
        };
        Self { engine, stop, targets, thread }
    }

    pub(crate) fn set_targets(&self, targets: Vec<AutoFrameTarget>) {
        if let Ok(mut slot) = self.targets.lock() {
            *slot = targets;
        }
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }

    pub(crate) fn serves(&self, e: &Arc<Shared>) -> bool {
        Weak::ptr_eq(&self.engine, &Arc::downgrade(e))
    }
}

impl Drop for AutoFrameWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
        }
    }
}

type TrackerKey = (Option<(String, i64)>, usize, String);

fn run(engine: &Weak<Shared>, source: &str, targets: &Mutex<Vec<AutoFrameTarget>>, stop: &AtomicBool) {
    let mut detector = FaceDetector::new();
    let mut trackers: HashMap<TrackerKey, AutoFrameTracker> = HashMap::new();
    let mut last_tick: Option<Instant> = None;

    while !stop.load(Ordering::Acquire) {
        let started = Instant::now();
        let Some(shared) = engine.upgrade() else { return };
        let e = &shared.engine;
        let current_targets = targets.lock().map(|t| t.clone()).unwrap_or_default();

        // Sync tracker configs while keeping smoothed position state alive.
        let keys: Vec<TrackerKey> =
            current_targets.iter().map(|t| (t.scene_item.clone(), t.filter_index, t.filter_name.clone())).collect();
        trackers.retain(|k, _| keys.contains(k));
        let mut config_changed = false;
        for t in &current_targets {
            let key = (t.scene_item.clone(), t.filter_index, t.filter_name.clone());
            trackers
                .entry(key)
                .and_modify(|tr| {
                    if tr.config() != t.config {
                        tr.set_config(t.config);
                        config_changed = true;
                    }
                })
                .or_insert_with(|| {
                    config_changed = true;
                    AutoFrameTracker::new(t.config)
                });
        }

        if !current_targets.is_empty()
            && let Some((src_id, size)) = e.source_named(source)
        {
            if !detector.is_available() {
                // No face detector available on this machine (e.g. imported collection without
                // YuNet weights): pass through uncropped instead of freezing a static zoom.
                for t in &current_targets {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let item_ref = t.scene_item.as_ref().map(|(s, id)| (s.as_str(), *id));
                    e.set_auto_frame(src_id, item_ref, t.filter_index, [0.0, 0.0, 1.0, 1.0]);
                }
            } else {
                let mut pushed = false;
                if let Some((w, h)) = size {
                    let (sw, sh) = ask_size(w, h);
                    if let Some(rgba) = e.snapshot_source_at(src_id, (sw, sh)) {
                        let faces = detector.detect(&rgba, sw, sh);
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        let dt_s = last_tick.map_or(EVERY.as_secs_f32(), |t| t.elapsed().as_secs_f32());
                        last_tick = Some(Instant::now());
                        for t in &current_targets {
                            if stop.load(Ordering::Acquire) {
                                return;
                            }
                            let key = (t.scene_item.clone(), t.filter_index, t.filter_name.clone());
                            if let Some(tr) = trackers.get_mut(&key) {
                                let rect = tr.update(&faces, dt_s);
                                let item_ref = t.scene_item.as_ref().map(|(s, id)| (s.as_str(), *id));
                                e.set_auto_frame(src_id, item_ref, t.filter_index, rect);
                            }
                        }
                        pushed = true;
                    }
                }
                if !pushed && config_changed && !stop.load(Ordering::Acquire) {
                    for t in &current_targets {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        let key = (t.scene_item.clone(), t.filter_index, t.filter_name.clone());
                        if let Some(tr) = trackers.get(&key) {
                            let item_ref = t.scene_item.as_ref().map(|(s, id)| (s.as_str(), *id));
                            e.set_auto_frame(src_id, item_ref, t.filter_index, tr.current_rect());
                        }
                    }
                }
            }
        }
        drop(shared);
        let rest = EVERY.saturating_sub(started.elapsed()).max(Duration::from_millis(10));
        std::thread::park_timeout(rest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_frame_plan_tracks_visible_shared_override_and_clone_targets() {
        let doc = json!({
            "sources": [
                {
                    "id": "av_capture_input_v2",
                    "name": "Cam",
                    "filters": [
                        {
                            "id": "ferrocast_auto_frame",
                            "name": "Center Stage",
                            "enabled": true,
                            "settings": { "zoom": 1.6, "speed": 0.4 }
                        }
                    ]
                },
                {
                    "id": "ferrocast_clone",
                    "name": "CamCopy",
                    "settings": { "clone": "Cam", "filters": true }
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": {
                        "items": [
                            { "id": 1, "name": "CamCopy", "visible": true },
                            {
                                "id": 2,
                                "name": "Cam",
                                "visible": true,
                                "ferrocast_filters": [
                                    {
                                        "id": "ferrocast_auto_frame",
                                        "name": "Tight",
                                        "enabled": true,
                                        "settings": { "zoom": 1.9 }
                                    }
                                ]
                            },
                            {
                                "id": 3,
                                "name": "Cam",
                                "visible": false,
                                "ferrocast_filters": [
                                    { "id": "ferrocast_auto_frame", "name": "Hidden", "enabled": true }
                                ]
                            }
                        ]
                    }
                }
            ]
        });
        let sources = doc["sources"].as_array().cloned().unwrap_or_default();
        let plan = auto_frame_plan(&sources, &doc);
        let cam_targets = &plan["Cam"];
        assert_eq!(cam_targets.len(), 2, "expected override + shared clone target: {cam_targets:?}");
        assert!(cam_targets.iter().any(|t| t.scene_item == Some(("Main".into(), 2)) && t.config.zoom == 1.9));
        assert!(cam_targets.iter().any(|t| t.scene_item.is_none() && t.config.zoom == 1.6));
    }

    #[test]
    fn options_and_defaults_stay_within_expected_ranges() {
        let opts = options();
        assert_eq!(opts.len(), 5);
        let multi = opts.iter().find(|o| o.key == "multi_person").expect("multi_person option");
        assert_eq!(multi.label, "Frame two people");
        assert_eq!(multi.kind, "bool");
        assert_eq!(multi.help, "Widen smoothly when a second person joins the shot.");
        assert_eq!(multi.default, Some(json!(true)));
        let d = defaults();
        assert_eq!(d["zoom"].to_string(), "1.35");
        assert_eq!(d["speed"].to_string(), "0.25");
        assert_eq!(d["headroom"].to_string(), "0.08");
        assert_eq!(d["deadzone"].to_string(), "0.04");
        for o in &opts {
            if let Some(def) = &o.default
                && def.is_f64()
            {
                assert!(
                    def.to_string().len() <= 6,
                    "expected exact decimal literal without f32 widening noise for {}: {def}",
                    o.key
                );
            }
        }
        let cfg = config_from(&d);
        assert_eq!(cfg, AutoFrameConfig::default());
        assert!(!config_from(&json!({ "multi_person": false })).multi_person);
        assert!(config_from(&json!({ "multi_person": "bad" })).multi_person);
        assert_eq!(kind().id, "ferrocast_auto_frame");
    }
}
