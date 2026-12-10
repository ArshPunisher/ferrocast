//! Alert rules (ordered) and the persisted alert queue.

use ferrocast_core::alert::{AlertRule, default_rules, platforms_for_kinds};
use ferrocast_core::design::{Design, DesignContent};
use ferrocast_core::event::Platform;
use ferrocast_core::overlay::{Widget, WidgetKind};
use ferrocast_core::queue::AlertQueue;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::error::{Result, StoreError};
use crate::{Store, now_ms};

/// Rules in the order the streamer arranged them. A new install gets the defaults, so
/// alerts work the moment an account is connected.
pub fn list(store: &Store) -> Result<Vec<AlertRule>> {
    let rules: Vec<AlertRule> = store.read(|c| {
        let mut st = c.prepare("SELECT rule FROM alert_rules ORDER BY position, id")?;
        Ok(st.query_map([], |r| super::from_json(0, r.get(0)?))?.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    if !rules.is_empty() || settings_seeded(store)? {
        return Ok(rules);
    }
    let defaults = default_rules();
    for r in &defaults {
        save(store, r)?;
    }
    super::settings::set(store, "alert_rules_seeded", &true)?;
    Ok(defaults)
}

fn settings_seeded(store: &Store) -> Result<bool> {
    Ok(super::settings::get::<bool>(store, "alert_rules_seeded")?.unwrap_or(false))
}

/// Validates and canonicalizes, then inserts or replaces a rule, keeping its position (new rules go last).
pub fn save(store: &Store, rule: &AlertRule) -> Result<()> {
    let mut canon = rule.clone();
    canon.canonicalize().map_err(|e| StoreError::Conflict(e.to_string()))?;
    let json = serde_json::to_string(&canon)?;
    store.write(|tx| {
        let pos: i64 = tx.query_row(
            "SELECT COALESCE((SELECT position FROM alert_rules WHERE id = ?1), (SELECT COALESCE(MAX(position), -1) + 1 FROM alert_rules))",
            [&canon.id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO alert_rules(id, position, rule, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET rule = excluded.rule, updated_at = excluded.updated_at",
            params![canon.id, pos, json, now_ms()],
        )?;
        Ok(())
    })
}

pub fn delete(store: &Store, id: &str) -> Result<()> {
    let n = store.write(|tx| Ok(tx.execute("DELETE FROM alert_rules WHERE id = ?1", [id])?))?;
    if n == 0 { Err(StoreError::NotFound("alert rule")) } else { Ok(()) }
}

/// Result of splitting one platform off a shared/global alert rule via clone-on-write.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClonedPlatformRule {
    pub parent: AlertRule,
    pub created: AlertRule,
    /// Remaining parent kinds on `platform` when only a strict subset of kinds was split off.
    pub sibling: Option<AlertRule>,
    pub updated_overlay_ids: Vec<String>,
    pub updated_design_ids: Vec<String>,
    /// Every rule after the change, read in the same transaction (not part of the API answer): the
    /// caller never has a saved split it cannot see because a second read failed.
    #[serde(skip)]
    pub rules: Vec<AlertRule>,
}

/// The rules in order, read inside a transaction.
fn rules_in_tx(tx: &rusqlite::Transaction<'_>) -> Result<Vec<AlertRule>> {
    let mut st = tx.prepare("SELECT rule FROM alert_rules ORDER BY position, id")?;
    Ok(st.query_map([], |r| super::from_json(0, r.get(0)?))?.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn append_rule_ids_to_alerts_config(config: &mut serde_json::Value, parent_id: &str, new_ids: &[&str]) -> bool {
    let Some(arr) = config.get_mut("rule_ids").and_then(serde_json::Value::as_array_mut) else {
        return false;
    };
    if !arr.iter().any(|x| x.as_str() == Some(parent_id)) {
        return false;
    }
    let mut changed = false;
    for &new_id in new_ids {
        if !arr.iter().any(|x| x.as_str() == Some(new_id)) {
            arr.push(serde_json::Value::String(new_id.to_string()));
            changed = true;
        }
    }
    changed
}

fn append_rule_ids_to_widgets(widgets: &mut [Widget], parent_id: &str, new_ids: &[&str]) -> bool {
    let mut changed = false;
    for w in widgets {
        if w.kind == WidgetKind::Alerts && append_rule_ids_to_alerts_config(&mut w.config, parent_id, new_ids) {
            changed = true;
        }
    }
    changed
}

fn append_rule_ids_to_design(design: &mut Design, parent_id: &str, new_ids: &[&str]) -> bool {
    match &mut design.content {
        DesignContent::Theme(t) => {
            let mut changed = false;
            for scene in &mut t.scenes {
                if append_rule_ids_to_widgets(&mut scene.layers, parent_id, new_ids) {
                    changed = true;
                }
            }
            changed
        }
        DesignContent::Scene(s) => append_rule_ids_to_widgets(&mut s.layers, parent_id, new_ids),
        DesignContent::Widget(w) => {
            w.widget == WidgetKind::Alerts && append_rule_ids_to_alerts_config(&mut w.config, parent_id, new_ids)
        }
        DesignContent::Alert(_) => false,
    }
}

fn rule_id_exists(tx: &rusqlite::Transaction<'_>, id: &str) -> rusqlite::Result<bool> {
    tx.query_row("SELECT EXISTS(SELECT 1 FROM alert_rules WHERE id = ?1)", [id], |r| r.get(0))
}

fn next_platform_rule_id(
    tx: &rusqlite::Transaction<'_>,
    base: &str,
    platform: Platform,
    suffix: Option<&str>,
    exclude_id: Option<&str>,
) -> Result<String> {
    let tag = match suffix {
        Some(s) if !s.is_empty() => format!("{}_{s}", platform.key()),
        _ => platform.key().to_string(),
    };
    let is_taken = |id: &str| -> Result<bool> { Ok(exclude_id == Some(id) || rule_id_exists(tx, id)?) };
    let preferred = format!("{base}_{tag}");
    if preferred.len() <= 80 && !is_taken(&preferred)? {
        return Ok(preferred);
    }
    for n in 2u32..1000 {
        let candidate = format!("{preferred}_{n}");
        if candidate.len() <= 80 && !is_taken(&candidate)? {
            return Ok(candidate);
        }
    }
    // Keep generated ids within the 80-byte cloud-sync limit even if `base` is long.
    let mut prefix_end = base.len().min(40);
    while prefix_end > 0 && !base.is_char_boundary(prefix_end) {
        prefix_end -= 1;
    }
    let fallback = format!("{}_{}", &base[..prefix_end], crate::new_id());
    if fallback.len() <= 80 && !is_taken(&fallback)? {
        return Ok(fallback);
    }
    Ok(crate::new_id())
}

fn split_rule_kinds(parent_kinds: &[String], override_rule: Option<&AlertRule>) -> Result<(Vec<String>, Vec<String>)> {
    let requested = override_rule.map(|r| r.kinds.as_slice()).unwrap_or(&[]);
    // A request for a kind the rule no longer has (it was split by another screen since) would be
    // saved onto the kinds that are left: refuse it instead.
    if let Some(gone) = requested.iter().find(|k| !parent_kinds.contains(k)) {
        return Err(StoreError::Conflict(format!(
            "That alert rule no longer has the {gone} alert (it was changed in another screen). Reload and try again."
        )));
    }
    let is_strict_subset = !requested.is_empty() && parent_kinds.iter().any(|k| !requested.contains(k));
    if !is_strict_subset {
        return Ok((parent_kinds.to_vec(), Vec::new()));
    }
    let mut split = Vec::with_capacity(requested.len());
    for k in requested {
        if !split.contains(k) {
            split.push(k.clone());
        }
    }
    let remaining = parent_kinds.iter().filter(|k| !split.contains(k)).cloned().collect();
    Ok((split, remaining))
}

fn build_created_rule(
    tx: &rusqlite::Transaction<'_>,
    parent: &AlertRule,
    platform: Platform,
    split_kinds: Vec<String>,
    override_rule: Option<AlertRule>,
) -> Result<AlertRule> {
    let mut created = match override_rule {
        Some(r) => r,
        None => {
            AlertRule { id: String::new(), name: format!("{} ({})", parent.name, platform.label()), ..parent.clone() }
        }
    };
    created.kinds = split_kinds;
    created.platforms = vec![platform];
    let requested_id = created.id.trim().to_string();
    let taken = requested_id.is_empty()
        || requested_id == parent.id
        || requested_id.chars().any(char::is_control)
        || requested_id.len() > 80
        || rule_id_exists(tx, &requested_id)?;
    created.id = if taken { next_platform_rule_id(tx, &parent.id, platform, None, None)? } else { requested_id };
    created.canonicalize().map_err(|e| StoreError::Conflict(e.to_string()))?;
    Ok(created)
}

fn propagate_rule_ids(
    tx: &rusqlite::Transaction<'_>,
    parent_id: &str,
    new_ids: &[&str],
    now: i64,
) -> Result<(Vec<String>, Vec<String>)> {
    // Atomically append every new rule id to every overlay whose AlertsConfig `rule_ids` contains `parent_id`.
    let mut updated_overlay_ids = Vec::new();
    let rows: Vec<(String, String)> = {
        let mut st = tx.prepare("SELECT id, widgets FROM overlays ORDER BY created_at")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (oid, wraw) in rows {
        let mut widgets: Vec<Widget> = serde_json::from_str(&wraw)
            .map_err(|e| StoreError::Corrupt { what: "overlay widgets", detail: e.to_string() })?;
        if append_rule_ids_to_widgets(&mut widgets, parent_id, new_ids) {
            let wjson = serde_json::to_string(&widgets)?;
            tx.execute("UPDATE overlays SET widgets = ?2, updated_at = ?3 WHERE id = ?1", params![oid, wjson, now])?;
            updated_overlay_ids.push(oid);
        }
    }

    // Atomically append every new rule id to every user design whose Alerts widget `rule_ids` contains `parent_id`.
    let mut updated_design_ids = Vec::new();
    let design_rows: Vec<(String, String)> = {
        let mut st = tx.prepare(
            "SELECT id, data FROM designs WHERE kind IN ('theme', 'scene', 'widget') ORDER BY created_at, id",
        )?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (did, draw) in design_rows {
        let mut design: Design =
            serde_json::from_str(&draw).map_err(|e| StoreError::Corrupt { what: "design", detail: e.to_string() })?;
        if design.built_in || design.branded {
            continue;
        }
        if append_rule_ids_to_design(&mut design, parent_id, new_ids) {
            design.updated_at = now.max(design.updated_at.saturating_add(1));
            let djson = serde_json::to_string(&design)?;
            tx.execute(
                "UPDATE designs SET data = ?2, updated_at = ?3 WHERE id = ?1",
                params![did, djson, design.updated_at],
            )?;
            updated_design_ids.push(did);
        }
    }

    Ok((updated_overlay_ids, updated_design_ids))
}

/// Clone-on-write migration for a single `(platform, kinds)` cell of an alert rule:
/// - Never splits global rules at startup.
/// - For multi-platform parents: keeps the parent on the other platforms with all its kinds,
///   creates the split rule for `(platform, split_kinds)`, and if any parent kinds remain outside
///   the split, creates a sibling rule copied from the parent for `(platform, remaining_kinds)`.
/// - For single-platform parents: keeps `platforms` unchanged; edits in place when all kinds are
///   kept, or splits `split_kinds` off into `created` while leaving `remaining_kinds` on the parent.
/// - Places every new rule directly after `parent` and atomically appends every new id to every
///   overlay and user design whose Alerts widget `rule_ids` array contains `parent_id`.
pub fn clone_for_platform(
    store: &Store,
    parent_id: &str,
    platform: Platform,
    override_rule: Option<AlertRule>,
) -> Result<ClonedPlatformRule> {
    if matches!(platform, Platform::Facebook | Platform::Ferrocast) {
        return Err(StoreError::Conflict(format!("{} doesn't have stream alerts.", platform.label())));
    }
    store.write(|tx| {
        let now = now_ms();
        let row: Option<(i64, String)> = tx
            .query_row("SELECT position, rule FROM alert_rules WHERE id = ?1", [parent_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((parent_pos, raw)) = row else {
            return Err(StoreError::NotFound("alert rule"));
        };
        let mut parent: AlertRule = serde_json::from_str(&raw)
            .map_err(|e| StoreError::Corrupt { what: "alert rule", detail: e.to_string() })?;

        let covered: Vec<Platform> =
            if parent.platforms.is_empty() { platforms_for_kinds(&parent.kinds) } else { parent.platforms.clone() };
        if !covered.contains(&platform) {
            return Err(StoreError::Conflict(format!("{} doesn't have that kind of alert.", platform.label())));
        }
        let remaining_platforms: Vec<Platform> = covered.into_iter().filter(|p| *p != platform).collect();
        let (split_kinds, remaining_kinds) = split_rule_kinds(&parent.kinds, override_rule.as_ref())?;

        // Single-platform full-kind edit: update in place and keep the parent's id, overlays, and designs.
        if remaining_platforms.is_empty() && remaining_kinds.is_empty() {
            if let Some(mut next) = override_rule {
                next.id = parent.id.clone();
                next.kinds = split_kinds;
                next.platforms = vec![platform];
                next.validate().map_err(|e| StoreError::Conflict(e.to_string()))?;
                parent = next;
            } else {
                parent.platforms = vec![platform];
                parent.validate().map_err(|e| StoreError::Conflict(e.to_string()))?;
            }
            let json = serde_json::to_string(&parent)?;
            tx.execute(
                "UPDATE alert_rules SET rule = ?2, updated_at = ?3 WHERE id = ?1",
                params![parent.id, json, now],
            )?;
            return Ok(ClonedPlatformRule {
                parent: parent.clone(),
                created: parent,
                sibling: None,
                updated_overlay_ids: Vec::new(),
                updated_design_ids: Vec::new(),
                rules: rules_in_tx(tx)?,
            });
        }

        let created = build_created_rule(tx, &parent, platform, split_kinds, override_rule)?;

        let sibling = if !remaining_platforms.is_empty() && !remaining_kinds.is_empty() {
            let sib_id = next_platform_rule_id(tx, &parent.id, platform, Some("rest"), Some(&created.id))?;
            let sib = AlertRule {
                id: sib_id,
                name: format!("{} ({})", parent.name, platform.label()),
                kinds: remaining_kinds.clone(),
                platforms: vec![platform],
                ..parent.clone()
            };
            sib.validate().map_err(|e| StoreError::Conflict(e.to_string()))?;
            Some(sib)
        } else {
            None
        };

        if remaining_platforms.is_empty() {
            parent.kinds = remaining_kinds;
        } else {
            // Narrow parent to the other platforms so disabled/edited child doesn't collide.
            parent.platforms = remaining_platforms;
        }
        parent.validate().map_err(|e| StoreError::Conflict(e.to_string()))?;

        let parent_json = serde_json::to_string(&parent)?;
        let created_json = serde_json::to_string(&created)?;
        let sibling_json = sibling.as_ref().map(serde_json::to_string).transpose()?;

        tx.execute(
            "UPDATE alert_rules SET rule = ?2, updated_at = ?3 WHERE id = ?1",
            params![parent.id, parent_json, now],
        )?;

        // Place every new rule directly after its parent so later rules keep their lower precedence.
        // `created` and `sibling` cover disjoint (platform, kind) cells, so their order between
        // themselves does not matter.
        let shift: i64 = if sibling.is_some() { 2 } else { 1 };
        tx.execute("UPDATE alert_rules SET position = position + ?2 WHERE position > ?1", params![parent_pos, shift])?;
        tx.execute(
            "INSERT INTO alert_rules(id, position, rule, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![created.id, parent_pos + 1, created_json, now],
        )?;
        if let (Some(sib), Some(sib_json)) = (&sibling, &sibling_json) {
            tx.execute(
                "INSERT INTO alert_rules(id, position, rule, updated_at) VALUES (?1, ?2, ?3, ?4)",
                params![sib.id, parent_pos + 2, sib_json, now],
            )?;
        }

        let mut new_ids = vec![created.id.as_str()];
        if let Some(ref sib) = sibling {
            new_ids.push(sib.id.as_str());
        }
        let (updated_overlay_ids, updated_design_ids) = propagate_rule_ids(tx, parent_id, &new_ids, now)?;

        let rules = rules_in_tx(tx)?;
        Ok(ClonedPlatformRule { parent, created, sibling, updated_overlay_ids, updated_design_ids, rules })
    })
}

pub fn load_queue(store: &Store) -> Result<Option<AlertQueue>> {
    let raw: Option<String> = store
        .read(|c| Ok(c.query_row("SELECT state FROM alert_queue WHERE id = 1", [], |r| r.get(0)).optional()?))?;
    match raw {
        None => Ok(None),
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| StoreError::Corrupt { what: "alert queue", detail: e.to_string() }),
    }
}

pub fn save_queue(store: &Store, q: &AlertQueue) -> Result<()> {
    let json = serde_json::to_string(q)?;
    store.write(|tx| {
        tx.execute(
            "INSERT INTO alert_queue(id, state) VALUES (1, ?1) ON CONFLICT(id) DO UPDATE SET state = excluded.state",
            [json],
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrocast_core::alert::{Condition, Variation, render, select};
    use ferrocast_core::event::Millis;
    use ferrocast_core::sample::any_sample;

    #[test]
    fn defaults_are_seeded_once_and_deleting_all_sticks() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let rules = list(&s).unwrap();
        assert_eq!(rules.len(), default_rules().len());
        for r in &rules {
            delete(&s, &r.id).unwrap();
        }
        assert!(list(&s).unwrap().is_empty(), "the streamer's choice to have no rules is kept");
    }

    #[test]
    fn order_is_kept_on_update_and_new_rules_go_last() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let mut rules = list(&s).unwrap();
        let first_id = rules[0].id.clone();
        rules[0].name = "Renamed".into();
        save(&s, &rules[0]).unwrap();
        let mut extra = rules[1].clone();
        extra.id = "zz-new".into();
        save(&s, &extra).unwrap();
        let after = list(&s).unwrap();
        assert_eq!(after[0].id, first_id);
        assert_eq!(after[0].name, "Renamed");
        assert_eq!(after.last().unwrap().id, "zz-new");
    }

    #[test]
    fn invalid_rules_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let mut r = list(&s).unwrap()[0].clone();
        r.kinds.clear();
        assert!(matches!(save(&s, &r), Err(StoreError::Conflict(_))));
        assert!(matches!(delete(&s, "missing"), Err(StoreError::NotFound(_))));
    }

    #[test]
    fn queue_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        assert!(load_queue(&s).unwrap().is_none());
        let rules = list(&s).unwrap();
        let e = any_sample("tip", Millis(0)).unwrap();
        let (r, v) = select(&rules, &e).unwrap();
        let mut q = AlertQueue::default();
        q.pause();
        q.enqueue(render("a1", r, v, &e), 0, Millis(0));
        save_queue(&s, &q).unwrap();
        drop(s);
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(load_queue(&s).unwrap(), Some(q));
    }

    #[test]
    fn old_global_rules_load_unchanged_without_startup_splitting() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let rules = list(&s).unwrap();
        // Global starter rules keep empty `platforms` and exact legacy ids on load.
        assert_eq!(rules.len(), default_rules().len());
        assert!(rules.iter().all(|r| r.platforms.is_empty()));
        assert!(rules.iter().any(|r| r.id == "follow"));
        assert!(rules.iter().any(|r| r.id == "sub"));
    }

    #[test]
    fn clone_on_write_keeps_overlays_firing_and_scopes_toggles() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let _rules = list(&s).unwrap();

        // Create two overlays: one scoped to ["follow", "sub"], one scoped to ["sub"] only,
        // plus one listening to all rules (`rule_ids: null`).
        let ov_scoped =
            crate::repo::overlays::create(&s, "Scoped", ferrocast_core::overlay::Preset::AlertsOnly).unwrap();
        let mut ov_edited = ov_scoped.clone();
        ov_edited.widgets[0].config["rule_ids"] = serde_json::json!(["follow", "sub"]);
        crate::repo::overlays::update(&s, &ov_edited).unwrap();

        let ov_no_follow =
            crate::repo::overlays::create(&s, "NoFollow", ferrocast_core::overlay::Preset::AlertsOnly).unwrap();
        let mut ov2 = ov_no_follow.clone();
        ov2.widgets[0].config["rule_ids"] = serde_json::json!(["sub"]);
        crate::repo::overlays::update(&s, &ov2).unwrap();

        let ov_all = crate::repo::overlays::create(&s, "All", ferrocast_core::overlay::Preset::AlertsOnly).unwrap();

        // Disable Follow ONLY on Kick via clone-on-write.
        let mut kick_off = default_rules().into_iter().find(|r| r.id == "follow").unwrap();
        kick_off.enabled = false;
        kick_off.name = "Follow (Kick)".into();
        let res = clone_for_platform(&s, "follow", Platform::Kick, Some(kick_off)).unwrap();

        assert_eq!(res.parent.id, "follow");
        assert_eq!(res.parent.platforms, vec![Platform::Twitch]);
        assert!(res.parent.enabled);
        assert_eq!(res.created.id, "follow_kick");
        assert_eq!(res.created.platforms, vec![Platform::Kick]);
        assert!(!res.created.enabled);
        assert_eq!(res.updated_overlay_ids, vec![ov_edited.id.clone()]);

        // Overlays containing `follow` now carry both `follow` and `follow_kick`.
        let reloaded = crate::repo::overlays::get(&s, &ov_edited.id).unwrap();
        assert_eq!(reloaded.widgets[0].config["rule_ids"], serde_json::json!(["follow", "sub", "follow_kick"]));
        // Overlays that excluded `follow` stayed untouched; `rule_ids: null` stayed null.
        let untouched = crate::repo::overlays::get(&s, &ov2.id).unwrap();
        assert_eq!(untouched.widgets[0].config["rule_ids"], serde_json::json!(["sub"]));
        let all = crate::repo::overlays::get(&s, &ov_all.id).unwrap();
        assert_eq!(all.widgets[0].config["rule_ids"], serde_json::Value::Null);

        // Twitch Follow still fires on the scoped overlay; Kick Follow is now turned off.
        let all_rules = list(&s).unwrap();
        let tw_follow = ferrocast_core::sample::sample("follow", Platform::Twitch, Millis(1)).unwrap();
        let tw_pick = select(&all_rules, &tw_follow).expect("twitch follow fires");
        assert_eq!(tw_pick.0.id, "follow");
        let allowed_ids: Vec<&str> =
            reloaded.widgets[0].config["rule_ids"].as_array().unwrap().iter().filter_map(|x| x.as_str()).collect();
        assert!(allowed_ids.contains(&tw_pick.0.id.as_str()));

        let kick_follow = ferrocast_core::sample::sample("follow", Platform::Kick, Millis(2)).unwrap();
        assert!(select(&all_rules, &kick_follow).is_none());
    }

    #[test]
    fn clone_for_platform_inserts_directly_after_parent_and_preserves_rule_selection() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();

        let defaults = list(&s).unwrap();
        let follow_idx = defaults.iter().position(|r| r.id == "follow").unwrap();
        let after_follow_id = defaults[follow_idx + 1].id.clone();

        let mut extra_follow = defaults[follow_idx].clone();
        extra_follow.id = "big_follow".into();
        extra_follow.name = "Big follow".into();
        extra_follow.platforms.clear();
        save(&s, &extra_follow).unwrap();

        let before = list(&s).unwrap();
        let before_ids: Vec<&str> = before.iter().map(|r| r.id.as_str()).collect();
        let kick_follow = ferrocast_core::sample::sample("follow", Platform::Kick, Millis(1)).unwrap();
        let tw_follow = ferrocast_core::sample::sample("follow", Platform::Twitch, Millis(2)).unwrap();
        assert_eq!(select(&before, &kick_follow).unwrap().0.id, "follow");
        assert_eq!(select(&before, &tw_follow).unwrap().0.id, "follow");

        let res = clone_for_platform(&s, "follow", Platform::Kick, None).unwrap();
        assert_eq!(res.parent.id, "follow");
        assert_eq!(res.created.id, "follow_kick");

        let after = list(&s).unwrap();
        let after_ids: Vec<&str> = after.iter().map(|r| r.id.as_str()).collect();
        let mut expected_ids = before_ids;
        expected_ids.insert(follow_idx + 1, "follow_kick");
        assert_eq!(after_ids, expected_ids);
        let expected_window = ["follow", "follow_kick", after_follow_id.as_str()];
        assert_eq!(&after_ids[follow_idx..=follow_idx + 2], &expected_window[..]);

        assert_eq!(select(&after, &kick_follow).unwrap().0.id, "follow_kick");
        assert_eq!(select(&after, &tw_follow).unwrap().0.id, "follow");

        // Splitting a rule later in the list leaves earlier rules and the parent's own position untouched.
        clone_for_platform(&s, "sub", Platform::Kick, None).unwrap();
        let positions: Vec<(String, i64)> = s
            .read(|c| {
                let mut st = c.prepare("SELECT id, position FROM alert_rules ORDER BY position, id")?;
                Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        assert_eq!(positions[0], ("follow".to_string(), 0));
        assert_eq!(positions[1], ("follow_kick".to_string(), 1));
        assert_eq!(positions[2], ("sub".to_string(), 2));
        assert_eq!(positions[3], ("sub_kick".to_string(), 3));
        assert_eq!(positions[4], ("gift".to_string(), 4));
        assert_eq!(positions.last(), Some(&("big_follow".to_string(), 10)));
    }

    fn scene_design_fixture(id: &str, alerts_rule_ids: serde_json::Value) -> Design {
        let raw = include_str!("../../../core/fixtures/designs/scene-design.json");
        let mut d: Design = serde_json::from_str(raw).unwrap();
        d.id = id.into();
        if let DesignContent::Scene(ref mut s) = d.content {
            s.layers.push(Widget::new(
                "alerts",
                WidgetKind::Alerts,
                (560, 80, 800, 420),
                serde_json::json!({ "theme": "molten", "rule_ids": alerts_rule_ids }),
            ));
        }
        d
    }

    #[test]
    fn clone_for_platform_updates_design_widgets_so_following_overlay_keeps_cloned_rule_after_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let _rules = list(&s).unwrap();

        let design =
            crate::repo::designs::insert(&s, &scene_design_fixture("scene_follow", serde_json::json!(["follow"])))
                .unwrap();
        let DesignContent::Scene(ref scene) = design.content else {
            panic!("expected scene design");
        };
        let link = ferrocast_core::overlay::DesignRef {
            id: design.id.clone(),
            scene: scene.key.clone(),
            branded: design.branded,
            follows: true,
        };
        let ov = crate::repo::overlays::create_from(&s, scene.as_overlay("new", Some(link))).unwrap();

        let res = clone_for_platform(&s, "follow", Platform::Kick, None).unwrap();
        assert_eq!(res.created.id, "follow_kick");
        assert_eq!(res.updated_overlay_ids, vec![ov.id.clone()]);
        assert_eq!(res.updated_design_ids, vec![design.id.clone()]);

        // The stored design now includes `follow_kick` alongside `follow`.
        let mut reloaded_design = crate::repo::designs::get(&s, &design.id).unwrap();
        let DesignContent::Scene(ref mut refreshed_scene) = reloaded_design.content else {
            panic!("expected scene design");
        };
        let design_alerts = refreshed_scene.layers.iter().find(|w| w.kind == WidgetKind::Alerts).unwrap();
        assert_eq!(design_alerts.config["rule_ids"], serde_json::json!(["follow", "follow_kick"]));

        // The split raised the design's revision, so a save based on the pre-split copy is stale.
        assert!(reloaded_design.updated_at > design.updated_at, "the split bumps the design revision");
        let mut stale = design.clone();
        let DesignContent::Scene(ref mut stale_scene) = stale.content else { unreachable!() };
        stale_scene.name = "Stale editor".into();
        assert!(matches!(
            crate::repo::designs::update_if_unchanged(&s, &stale, Some(design.updated_at)),
            Err(StoreError::Changed("design"))
        ));
        let still = crate::repo::designs::get(&s, &design.id).unwrap();
        let DesignContent::Scene(ref still_scene) = still.content else { unreachable!() };
        assert_ne!(still_scene.name, "Stale editor");
        let still_alerts = still_scene.layers.iter().find(|w| w.kind == WidgetKind::Alerts).unwrap();
        assert_eq!(still_alerts.config["rule_ids"], serde_json::json!(["follow", "follow_kick"]));

        // Simulate saving a design edit and refreshing the following overlay from the design's layers
        // (matching `Engine::refresh_following` / `place_scene`).
        refreshed_scene.name = "Be right back (edited)".into();
        let saved_design = crate::repo::designs::update(&s, &reloaded_design).unwrap();
        let DesignContent::Scene(saved_scene) = saved_design.content else {
            panic!("expected scene design");
        };
        let mut following = crate::repo::overlays::get(&s, &ov.id).unwrap();
        assert!(following.design.as_ref().is_some_and(|d| d.follows));
        following.widgets = saved_scene.layers;
        let refreshed_ov = crate::repo::overlays::update(&s, &following).unwrap();

        let ov_alerts = refreshed_ov.widgets.iter().find(|w| w.kind == WidgetKind::Alerts).unwrap();
        assert_eq!(ov_alerts.config["rule_ids"], serde_json::json!(["follow", "follow_kick"]));
    }

    #[test]
    fn clone_for_platform_updates_theme_and_widget_designs_and_skips_built_ins() {
        use ferrocast_core::design::{ThemeContent, WidgetContent};

        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let _rules = list(&s).unwrap();

        let base = scene_design_fixture("base", serde_json::json!(["follow", "sub"]));
        let DesignContent::Scene(mut in_game) = base.content.clone() else {
            panic!("expected scene design");
        };
        in_game.key = "in_game".into();
        in_game.name = "In game".into();
        in_game.layers.push(Widget::new(
            "alerts_all",
            WidgetKind::Alerts,
            (100, 100, 400, 300),
            serde_json::json!({ "theme": "molten", "rule_ids": null }),
        ));
        let DesignContent::Scene(brb) = scene_design_fixture("brb_base", serde_json::json!(["sub"])).content else {
            panic!("expected scene design");
        };
        let mut theme_design = base.clone();
        theme_design.id = "theme_multi".into();
        theme_design.name = "Theme multi".into();
        theme_design.content = DesignContent::Theme(ThemeContent { scenes: vec![in_game, brb], alert_design: None });
        crate::repo::designs::insert(&s, &theme_design).unwrap();

        let mut widget_design = base.clone();
        widget_design.id = "widget_alerts".into();
        widget_design.name = "Alerts widget".into();
        widget_design.content = DesignContent::Widget(WidgetContent {
            widget: WidgetKind::Alerts,
            w: 800,
            h: 420,
            config: serde_json::json!({ "theme": "molten", "rule_ids": ["follow"] }),
            style: serde_json::json!({ "accent": "#ffa424" }),
        });
        crate::repo::designs::insert(&s, &widget_design).unwrap();

        // Even if a read-only built-in/branded row ever appeared in `designs`, clone_for_platform leaves it untouched.
        let mut builtin_row = scene_design_fixture("builtin.forge", serde_json::json!(["follow"]));
        builtin_row.built_in = true;
        builtin_row.branded = true;
        let builtin_json = serde_json::to_string(&builtin_row).unwrap();
        s.write(|tx| {
            tx.execute(
                "INSERT INTO designs(id, kind, name, data, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![builtin_row.id, builtin_row.kind().key(), builtin_row.name, builtin_json, 0i64, 0i64],
            )?;
            Ok(())
        })
        .unwrap();

        let res = clone_for_platform(&s, "follow", Platform::Kick, None).unwrap();
        assert_eq!(res.updated_design_ids, vec!["theme_multi".to_string(), "widget_alerts".to_string()]);

        let theme_after = crate::repo::designs::get(&s, "theme_multi").unwrap();
        let DesignContent::Theme(theme_after) = theme_after.content else {
            panic!("expected theme design");
        };
        assert_eq!(
            theme_after.scenes[0].layers.iter().find(|w| w.id == "alerts").unwrap().config["rule_ids"],
            serde_json::json!(["follow", "sub", "follow_kick"])
        );
        assert_eq!(
            theme_after.scenes[0].layers.iter().find(|w| w.id == "alerts_all").unwrap().config["rule_ids"],
            serde_json::Value::Null
        );
        assert_eq!(
            theme_after.scenes[1].layers.iter().find(|w| w.id == "alerts").unwrap().config["rule_ids"],
            serde_json::json!(["sub"])
        );

        let widget_after = crate::repo::designs::get(&s, "widget_alerts").unwrap();
        let DesignContent::Widget(widget_after) = widget_after.content else {
            panic!("expected widget design");
        };
        assert_eq!(widget_after.config["rule_ids"], serde_json::json!(["follow", "follow_kick"]));

        let builtin_after = crate::repo::designs::get(&s, "builtin.forge").unwrap();
        let DesignContent::Scene(builtin_after) = builtin_after.content else {
            panic!("expected scene design");
        };
        assert_eq!(
            builtin_after.layers.iter().find(|w| w.id == "alerts").unwrap().config["rule_ids"],
            serde_json::json!(["follow"])
        );

        // Single-platform in-place update does not modify overlays or designs.
        let single_res = clone_for_platform(&s, "follow", Platform::Twitch, None).unwrap();
        assert!(single_res.updated_overlay_ids.is_empty());
        assert!(single_res.updated_design_ids.is_empty());
    }

    #[test]
    fn clone_for_platform_splits_multi_kind_rule_with_sibling_preserving_other_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        for r in list(&s).unwrap() {
            delete(&s, &r.id).unwrap();
        }

        let mut big_raid = Variation::new("big-raid", "Huge raid: {viewers_text}!");
        big_raid.name = "Big raid".into();
        big_raid.priority = 5;
        big_raid.condition = Some(Condition::AmountAtLeast { value: 10.0, currency: None });

        let mut base_var = Variation::new("combo-default", "{name} arrived!");
        base_var.sound = Some("builtin:lift".into());

        let combo = AlertRule {
            id: "combo".into(),
            name: "Follow & Raid".into(),
            enabled: true,
            kinds: vec!["follow".into(), "raid".into()],
            platforms: Vec::new(),
            variations: vec![base_var, big_raid],
            interrupt: true,
        };
        save(&s, &combo).unwrap();

        let mut fallback_raid = default_rules().into_iter().find(|r| r.id == "raid").unwrap();
        fallback_raid.id = "fallback_raid".into();
        save(&s, &fallback_raid).unwrap();

        let ov_scoped =
            crate::repo::overlays::create(&s, "Scoped", ferrocast_core::overlay::Preset::AlertsOnly).unwrap();
        let mut ov_edited = ov_scoped.clone();
        ov_edited.widgets[0].config["rule_ids"] = serde_json::json!(["combo", "fallback_raid"]);
        crate::repo::overlays::update(&s, &ov_edited).unwrap();

        let ov_other = crate::repo::overlays::create(&s, "Other", ferrocast_core::overlay::Preset::AlertsOnly).unwrap();
        let mut ov_other_edited = ov_other.clone();
        ov_other_edited.widgets[0].config["rule_ids"] = serde_json::json!(["fallback_raid"]);
        crate::repo::overlays::update(&s, &ov_other_edited).unwrap();

        let ov_all = crate::repo::overlays::create(&s, "All", ferrocast_core::overlay::Preset::AlertsOnly).unwrap();

        let design =
            crate::repo::designs::insert(&s, &scene_design_fixture("scene_combo", serde_json::json!(["combo"])))
                .unwrap();

        // Edit one event (follow) on Kick and turn it off; Raid on Kick must stay enabled via sibling.
        let mut kick_follow_off = combo.clone();
        kick_follow_off.enabled = false;
        kick_follow_off.name = "Follow (Kick)".into();
        kick_follow_off.kinds = vec!["follow".into()];

        let res = clone_for_platform(&s, "combo", Platform::Kick, Some(kick_follow_off)).unwrap();

        assert_eq!(res.parent.id, "combo");
        assert_eq!(res.parent.kinds, vec!["follow".to_string(), "raid".to_string()]);
        assert_eq!(res.parent.platforms, vec![Platform::Twitch]);
        assert!(res.parent.enabled);

        assert_eq!(res.created.id, "combo_kick");
        assert_eq!(res.created.kinds, vec!["follow".to_string()]);
        assert_eq!(res.created.platforms, vec![Platform::Kick]);
        assert!(!res.created.enabled);

        let sibling = res.sibling.as_ref().expect("remaining kinds on kick must move to a sibling rule");
        assert_ne!(sibling.id, res.parent.id);
        assert_ne!(sibling.id, res.created.id);
        assert_eq!(sibling.kinds, vec!["raid".to_string()]);
        assert_eq!(sibling.platforms, vec![Platform::Kick]);
        assert!(sibling.enabled);
        assert_eq!(sibling.variations, combo.variations);
        assert_eq!(sibling.interrupt, combo.interrupt);

        let serialized = serde_json::to_value(&res).unwrap();
        assert_eq!(serialized["sibling"]["id"], sibling.id);

        // Both new rules sit directly after the parent, before `fallback_raid`.
        let all_rules = list(&s).unwrap();
        let ids: Vec<&str> = all_rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["combo", res.created.id.as_str(), sibling.id.as_str(), "fallback_raid"]);

        // Kick Raid selects the sibling (and its copied condition/variation), not `fallback_raid`.
        let kick_raid = ferrocast_core::sample::sample("raid", Platform::Kick, Millis(1)).unwrap();
        let (picked_rule, picked_var) = select(&all_rules, &kick_raid).expect("kick raid fires via sibling");
        assert_eq!(picked_rule.id, sibling.id);
        assert_eq!(picked_var.id, "big-raid");

        // Kick Follow does NOT select the parent (the created rule is disabled).
        let kick_follow = ferrocast_core::sample::sample("follow", Platform::Kick, Millis(2)).unwrap();
        assert!(select(&all_rules, &kick_follow).is_none());

        // Twitch Follow and Twitch Raid continue to select the parent.
        let tw_follow = ferrocast_core::sample::sample("follow", Platform::Twitch, Millis(3)).unwrap();
        let tw_raid = ferrocast_core::sample::sample("raid", Platform::Twitch, Millis(4)).unwrap();
        assert_eq!(select(&all_rules, &tw_follow).unwrap().0.id, "combo");
        assert_eq!(select(&all_rules, &tw_raid).unwrap().0.id, "combo");

        // Overlays and designs with explicit `rule_ids` containing `combo` get both new ids.
        assert_eq!(res.updated_overlay_ids, vec![ov_edited.id.clone()]);
        assert_eq!(res.updated_design_ids, vec![design.id.clone()]);

        let reloaded_ov = crate::repo::overlays::get(&s, &ov_edited.id).unwrap();
        assert_eq!(
            reloaded_ov.widgets[0].config["rule_ids"],
            serde_json::json!(["combo", "fallback_raid", res.created.id, sibling.id])
        );
        let untouched_ov = crate::repo::overlays::get(&s, &ov_other_edited.id).unwrap();
        assert_eq!(untouched_ov.widgets[0].config["rule_ids"], serde_json::json!(["fallback_raid"]));
        let all_ov = crate::repo::overlays::get(&s, &ov_all.id).unwrap();
        assert_eq!(all_ov.widgets[0].config["rule_ids"], serde_json::Value::Null);

        let reloaded_design = crate::repo::designs::get(&s, &design.id).unwrap();
        let DesignContent::Scene(scene) = reloaded_design.content else {
            panic!("expected scene design");
        };
        let design_alerts = scene.layers.iter().find(|w| w.kind == WidgetKind::Alerts).unwrap();
        assert_eq!(design_alerts.config["rule_ids"], serde_json::json!(["combo", res.created.id, sibling.id]));
    }

    #[test]
    fn clone_for_platform_splits_single_platform_multi_kind_rule_without_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        for r in list(&s).unwrap() {
            delete(&s, &r.id).unwrap();
        }

        let mut tw_var = Variation::new("tw-combo-default", "{name} on Twitch!");
        tw_var.sound = Some("builtin:glint".into());
        let tw_combo = AlertRule {
            id: "tw_combo".into(),
            name: "Twitch Follow & Raid".into(),
            enabled: true,
            kinds: vec!["follow".into(), "raid".into()],
            platforms: vec![Platform::Twitch],
            variations: vec![tw_var],
            interrupt: false,
        };
        save(&s, &tw_combo).unwrap();

        let mut later_follow = default_rules().into_iter().find(|r| r.id == "follow").unwrap();
        later_follow.id = "later_follow".into();
        later_follow.platforms = vec![Platform::Twitch];
        save(&s, &later_follow).unwrap();

        let ov = crate::repo::overlays::create(&s, "TwitchOnly", ferrocast_core::overlay::Preset::AlertsOnly).unwrap();
        let mut ov_edited = ov.clone();
        ov_edited.widgets[0].config["rule_ids"] = serde_json::json!(["tw_combo"]);
        crate::repo::overlays::update(&s, &ov_edited).unwrap();

        let design =
            crate::repo::designs::insert(&s, &scene_design_fixture("scene_tw_combo", serde_json::json!(["tw_combo"])))
                .unwrap();

        let mut split_follow = tw_combo.clone();
        split_follow.kinds = vec!["follow".into()];
        split_follow.name = "Twitch Follow".into();
        split_follow.variations[0].title = "{name} followed on Twitch!".into();

        let res = clone_for_platform(&s, "tw_combo", Platform::Twitch, Some(split_follow)).unwrap();

        assert_eq!(res.parent.id, "tw_combo");
        assert_eq!(res.parent.platforms, vec![Platform::Twitch]);
        assert_eq!(res.parent.kinds, vec!["raid".to_string()]);

        assert_eq!(res.created.id, "tw_combo_twitch");
        assert_eq!(res.created.platforms, vec![Platform::Twitch]);
        assert_eq!(res.created.kinds, vec!["follow".to_string()]);
        assert_eq!(res.created.variations[0].title, "{name} followed on Twitch!");
        assert!(res.sibling.is_none());

        assert_eq!(res.updated_overlay_ids, vec![ov_edited.id.clone()]);
        assert_eq!(res.updated_design_ids, vec![design.id.clone()]);

        let all_rules = list(&s).unwrap();
        let ids: Vec<&str> = all_rules.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["tw_combo", "tw_combo_twitch", "later_follow"]);
        // The split hands back the rules it left behind, read in its own transaction.
        assert_eq!(res.rules, all_rules);

        let tw_follow = ferrocast_core::sample::sample("follow", Platform::Twitch, Millis(1)).unwrap();
        let tw_raid = ferrocast_core::sample::sample("raid", Platform::Twitch, Millis(2)).unwrap();
        let kick_raid = ferrocast_core::sample::sample("raid", Platform::Kick, Millis(3)).unwrap();
        assert_eq!(select(&all_rules, &tw_follow).unwrap().0.id, "tw_combo_twitch");
        assert_eq!(select(&all_rules, &tw_raid).unwrap().0.id, "tw_combo");
        assert!(select(&all_rules, &kick_raid).is_none());

        let reloaded_ov = crate::repo::overlays::get(&s, &ov_edited.id).unwrap();
        assert_eq!(reloaded_ov.widgets[0].config["rule_ids"], serde_json::json!(["tw_combo", "tw_combo_twitch"]));

        let reloaded_design = crate::repo::designs::get(&s, &design.id).unwrap();
        let DesignContent::Scene(scene) = reloaded_design.content else {
            panic!("expected scene design");
        };
        let design_alerts = scene.layers.iter().find(|w| w.kind == WidgetKind::Alerts).unwrap();
        assert_eq!(design_alerts.config["rule_ids"], serde_json::json!(["tw_combo", "tw_combo_twitch"]));

        // A stale screen replays "save Follow" on the parent, which now owns only Raid: refused,
        // and the Follow title is not written onto Raid.
        let mut replay = tw_combo.clone();
        replay.kinds = vec!["follow".into()];
        replay.variations[0].title = "stale follow title".into();
        let err = clone_for_platform(&s, "tw_combo", Platform::Twitch, Some(replay)).unwrap_err();
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        assert!(err.to_string().contains("no longer has"), "{err}");
        let after = list(&s).unwrap();
        assert!(after.iter().all(|r| r.variations.iter().all(|v| v.title != "stale follow title")));

        // Editing the remaining single kind on that platform edits in place without adding ids.
        let mut raid_edit = res.parent.clone();
        raid_edit.variations[0].title = "{name} raided Twitch!".into();
        let in_place = clone_for_platform(&s, "tw_combo", Platform::Twitch, Some(raid_edit)).unwrap();
        assert_eq!(in_place.parent.id, "tw_combo");
        assert_eq!(in_place.created.id, "tw_combo");
        assert_eq!(in_place.parent.kinds, vec!["raid".to_string()]);
        assert!(in_place.sibling.is_none());
        assert!(in_place.updated_overlay_ids.is_empty());
        assert!(in_place.updated_design_ids.is_empty());
    }
}
