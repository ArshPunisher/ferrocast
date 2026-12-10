//! The streamer's own designs (API.md §4 Designs). Built-ins live in the app, not here.
//!
//! Every row holds the whole `Design` as JSON; `kind` and `name` are copied out so lists and
//! "is this in use" checks don't parse every document.

use ferrocast_core::design::{Design, DesignKind};
use rusqlite::{OptionalExtension, params};

use crate::error::{Result, StoreError};
use crate::{Store, now_ms};

/// Settings key for the alert design every alert plays with (`null` = the rules' own look).
pub const ACTIVE_ALERT_KEY: &str = "alert_design";
/// The alert design a new install starts with (a built-in drawn character).
pub const DEFAULT_ALERT: &str = ferrocast_core::design::DEFAULT_ALERT;

fn canonicalized(d: &Design) -> Result<Design> {
    if d.built_in || d.branded {
        return Err(StoreError::Conflict("Built-in designs ship with the app and can't be saved as your own.".into()));
    }
    let mut out = d.clone();
    out.canonicalize().map_err(|e| StoreError::Conflict(e.to_string()))?;
    Ok(out)
}

/// Newest first.
pub fn list(store: &Store) -> Result<Vec<Design>> {
    store.read(|c| {
        let mut st = c.prepare("SELECT data FROM designs ORDER BY updated_at DESC, id")?;
        Ok(st.query_map([], |r| super::from_json(0, r.get(0)?))?.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

pub fn get(store: &Store, id: &str) -> Result<Design> {
    store
        .read(|c| {
            Ok(c.query_row("SELECT data FROM designs WHERE id = ?1", [id], |r| super::from_json(0, r.get(0)?))
                .optional()?)
        })?
        .ok_or(StoreError::NotFound("design"))
}

/// Saves a new design. The caller has already made it the streamer's own
/// (`Design::into_user`), so the id is fresh and branding is off.
pub fn insert(store: &Store, d: &Design) -> Result<Design> {
    let saved = canonicalized(d)?;
    let json = serde_json::to_string(&saved)?;
    store.write(|tx| {
        tx.execute(
            "INSERT INTO designs(id, kind, name, data, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![saved.id, saved.kind().key(), saved.name.trim(), json, saved.created_at, saved.updated_at],
        )?;
        Ok(())
    })?;
    Ok(saved)
}

/// Saves an edit. The kind can't change (an alert look doesn't become a theme), and the
/// creation time and origin stay what they were.
pub fn update(store: &Store, d: &Design) -> Result<Design> {
    save_update(store, d, false, None)
}

/// `update` that refuses a stale save: `base_updated_at` is the `updated_at` the editor loaded.
/// If the stored design has changed since (another screen saved, or a rule was split into a new
/// platform rule), nothing is written and the answer is `StoreError::Changed`. The check and the
/// write share one transaction on the single writer, so no save can slip in between.
pub fn update_if_unchanged(store: &Store, d: &Design, base_updated_at: Option<i64>) -> Result<Design> {
    save_update(store, d, false, base_updated_at)
}

/// The Store's own replacement of an installed design by a new version of its package. Like
/// `update`, but a design that has no package id yet takes the one `d` carries (so a later
/// version is matched by identity). Only the package import calls this; the API's edit can't.
pub fn update_import(store: &Store, d: &Design) -> Result<Design> {
    save_update(store, d, true, None)
}

fn save_update(store: &Store, d: &Design, record_source: bool, base_updated_at: Option<i64>) -> Result<Design> {
    let canon = canonicalized(d)?;
    store.write(|tx| {
        // Read inside the write transaction: what we compare is what we replace.
        let raw: Option<String> =
            tx.query_row("SELECT data FROM designs WHERE id = ?1", [&canon.id], |r| r.get(0)).optional()?;
        let Some(raw) = raw else { return Err(StoreError::NotFound("design")) };
        let current: Design =
            serde_json::from_str(&raw).map_err(|e| StoreError::Corrupt { what: "design", detail: e.to_string() })?;
        if base_updated_at.is_some_and(|base| base != current.updated_at) {
            return Err(StoreError::Changed("design"));
        }
        if current.kind() != canon.kind() {
            return Err(StoreError::Conflict(format!(
                "This design is a{} {} design; it can't become a {} design.",
                if current.kind() == DesignKind::Alert { "n" } else { "" },
                current.kind().key(),
                canon.kind().key()
            )));
        }
        let mut saved = canon;
        saved.created_at = current.created_at;
        saved.origin = current.origin;
        if record_source && saved.origin.source.is_none() {
            saved.origin.source = d.origin.source.clone();
        }
        saved.updated_at = now_ms().max(current.updated_at.saturating_add(1));
        saved.name = saved.name.trim().to_string();
        saved.schema = saved.required_schema();
        // Only built-ins are part of the paid catalogue; the streamer's own never are.
        saved.pro = false;
        let json = serde_json::to_string(&saved)?;
        tx.execute(
            "UPDATE designs SET name = ?2, data = ?3, updated_at = ?4 WHERE id = ?1",
            params![saved.id, saved.name, json, saved.updated_at],
        )?;
        Ok(saved)
    })
}

pub fn delete(store: &Store, id: &str) -> Result<()> {
    let n = store.write(|tx| Ok(tx.execute("DELETE FROM designs WHERE id = ?1", [id])?))?;
    if n == 0 { Err(StoreError::NotFound("design")) } else { Ok(()) }
}

/// The alert design in use, if any.
pub fn active_alert(store: &Store) -> Result<Option<String>> {
    Ok(super::settings::get::<Option<String>>(store, ACTIVE_ALERT_KEY)?.flatten())
}

pub fn set_active_alert(store: &Store, id: Option<&str>) -> Result<()> {
    super::settings::set(store, ACTIVE_ALERT_KEY, &id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrocast_core::design::{Origin, OriginKind};

    fn design(id: &str) -> Design {
        let raw = include_str!("../../../core/fixtures/designs/alert-design.json");
        let mut d: Design = serde_json::from_str(raw).unwrap();
        d.id = id.into();
        d
    }

    #[test]
    fn insert_list_update_delete() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        assert!(list(&s).unwrap().is_empty());
        let a = insert(&s, &design("a")).unwrap();
        let mut b = design("b");
        b.updated_at = a.updated_at + 10;
        insert(&s, &b).unwrap();
        assert_eq!(list(&s).unwrap().iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["b", "a"], "newest first");
        let mut edited = get(&s, "a").unwrap();
        edited.name = "  Renamed  ".into();
        edited.origin = Origin { kind: OriginKind::Import, from: Some("forged".into()), source: None };
        edited.created_at = 999;
        edited.pro = true;
        let saved = update(&s, &edited).unwrap();
        assert!(!saved.pro, "your own design is never Pro");
        assert_eq!(saved.name, "Renamed");
        assert_eq!(saved.origin, a.origin, "the origin can't be rewritten");
        assert_eq!(saved.created_at, a.created_at);
        assert!(saved.updated_at > a.updated_at);
        assert_eq!(list(&s).unwrap()[0].id, "a", "an edit moves it to the top");
        delete(&s, "a").unwrap();
        assert!(matches!(get(&s, "a"), Err(StoreError::NotFound("design"))));
        assert!(matches!(delete(&s, "a"), Err(StoreError::NotFound(_))));
        assert!(matches!(update(&s, &design("missing")), Err(StoreError::NotFound(_))));
    }

    #[test]
    fn a_stale_save_is_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        insert(&s, &design("a")).unwrap();
        // Two screens load the same copy.
        let loaded = get(&s, "a").unwrap();
        let base = loaded.updated_at;
        // Screen B saves first.
        let mut b = loaded.clone();
        b.name = "From B".into();
        let after_b = update_if_unchanged(&s, &b, Some(base)).unwrap();
        assert!(after_b.updated_at > base, "a save raises the revision");
        // Screen A saves its stale copy.
        let mut a = loaded;
        a.name = "From A".into();
        assert!(matches!(update_if_unchanged(&s, &a, Some(base)), Err(StoreError::Changed("design"))));
        let kept = get(&s, "a").unwrap();
        assert_eq!(kept.name, "From B", "the stale save wrote nothing");
        assert_eq!(kept.updated_at, after_b.updated_at);
        // Saving from the latest revision works again.
        a.name = "From A, reloaded".into();
        let ok = update_if_unchanged(&s, &a, Some(after_b.updated_at)).unwrap();
        assert_eq!(get(&s, "a").unwrap().name, "From A, reloaded");
        assert!(ok.updated_at > after_b.updated_at);
    }

    #[test]
    fn a_save_without_a_precondition_still_lands() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        insert(&s, &design("a")).unwrap();
        let mut old = get(&s, "a").unwrap();
        let mut newer = old.clone();
        newer.name = "Newer".into();
        update(&s, &newer).unwrap();
        old.name = "Old client".into();
        update(&s, &old).unwrap();
        assert_eq!(get(&s, "a").unwrap().name, "Old client", "old clients and plugins keep last-write-wins");
        old.name = "None given".into();
        update_if_unchanged(&s, &old, None).unwrap();
        assert_eq!(get(&s, "a").unwrap().name, "None given");
        assert!(matches!(update_if_unchanged(&s, &design("missing"), Some(1)), Err(StoreError::NotFound(_))));
    }

    #[test]
    fn built_ins_invalid_designs_and_kind_changes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let mut branded = design("x");
        branded.built_in = true;
        branded.branded = true;
        assert!(matches!(insert(&s, &branded), Err(StoreError::Conflict(_))));
        let mut bad = design("y");
        bad.name = String::new();
        assert!(matches!(insert(&s, &bad), Err(StoreError::Conflict(m)) if m.starts_with("name:")));
        insert(&s, &design("z")).unwrap();
        let scene = include_str!("../../../core/fixtures/designs/scene-design.json");
        let mut other: Design = serde_json::from_str(scene).unwrap();
        other.id = "z".into();
        assert!(matches!(update(&s, &other), Err(StoreError::Conflict(m)) if m.contains("can't become")));
        assert!(matches!(insert(&s, &design("z")), Err(StoreError::Sql(_))), "ids are unique");
    }

    #[test]
    fn the_active_alert_design_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(active_alert(&s).unwrap().as_deref(), Some(DEFAULT_ALERT), "a new install starts with one");
        set_active_alert(&s, Some("builtin.molten")).unwrap();
        assert_eq!(active_alert(&s).unwrap().as_deref(), Some("builtin.molten"));
        set_active_alert(&s, None).unwrap();
        assert_eq!(active_alert(&s).unwrap(), None);
    }

    #[test]
    fn update_if_unchanged_saturates_when_updated_at_is_i64_max() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let mut max_d = design("max");
        max_d.updated_at = i64::MAX;
        insert(&s, &max_d).unwrap();

        assert!(matches!(update_if_unchanged(&s, &max_d, Some(0)), Err(StoreError::Changed("design"))));
        max_d.name = "Still saves".into();
        let saved = update_if_unchanged(&s, &max_d, Some(i64::MAX)).unwrap();
        assert_eq!(saved.updated_at, i64::MAX);
        assert_eq!(get(&s, "max").unwrap().name, "Still saves");
    }
}
