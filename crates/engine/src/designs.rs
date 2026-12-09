//! Designs (API.md §4 Designs): the built-in catalogue that ships with the app, the
//! streamer's own designs, the alert design every alert plays with, "Use" (turning a theme
//! or scene into overlays) and `.ferrodesign` files.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use ferrocast_core::design::{DEFAULT_ALERT, Design, DesignContent, DesignKind, Origin, OriginKind, is_brand_layer};
use ferrocast_core::overlay::{DesignRef, MAX_WIDGETS, Overlay, Widget};
use ferrocast_store::designfile::{self, DesignFileError};
use ferrocast_store::{StoreError, repo};
use serde::{Deserialize, Serialize};

use crate::snapshot::OverlayView;
use crate::{Engine, EngineError, now};

/// Built-in ids all start with this; the streamer's own never do.
pub const BUILTIN_PREFIX: &str = "builtin.";
pub(crate) const PINNED_BUILTIN_ALERT_KEY: &str = "pinned_builtin_alert";

/// What "Use" should do (API.md `POST /designs/{id}/use`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UseRequest {
    /// Put the scene on this overlay (its URL stays the same) instead of making a new one.
    /// Required for widget designs.
    pub overlay_id: Option<String>,
    /// Theme scenes to use (keys); all of them when empty.
    pub scenes: Vec<String>,
    /// Themes: also play alerts with the theme's alert design (default true).
    pub alert_style: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UseResult {
    /// The alert design in use afterwards.
    pub alert_design: Option<String>,
    /// Overlays created or changed.
    pub overlays: Vec<OverlayView>,
}

fn built_in_refusal(action: &str) -> EngineError {
    EngineError::Refused {
        status: 409,
        code: "built_in",
        message: format!("Built-in designs can't be {action}."),
        hint: "Use Duplicate & customise to make your own copy, then change that.".into(),
        retry_after: None,
    }
}

fn store_err(e: StoreError) -> EngineError {
    match e {
        // The store's checks say what's wrong with a field: that's a 400 for the API.
        StoreError::Conflict(m) if m.contains(':') && !m.contains("can't become") => EngineError::Invalid(m),
        other => EngineError::from(other),
    }
}

/// A save based on an out-of-date copy of a design (409 `design_changed`).
pub fn design_changed() -> EngineError {
    EngineError::Refused {
        status: 409,
        code: "design_changed",
        message: "This design changed in another screen. Reload to get the latest.".into(),
        hint: "Your edits here are not saved. Reload, then make them again.".into(),
        retry_after: None,
    }
}

/// A design-file problem as an API error with its own status.
pub fn design_file_error(e: DesignFileError) -> EngineError {
    let message = e.to_string();
    let (status, code, hint) = match e {
        DesignFileError::NotADesignFile => {
            (415, "bad_design_file", "Pick a .ferrodesign file exported from Ferrocast.")
        }
        DesignFileError::Unsafe(_) => {
            (415, "unsafe_design_file", "Ask whoever shared it to export it again from Ferrocast.")
        }
        DesignFileError::Damaged(_) => {
            (415, "damaged_design_file", "The file may not have finished downloading. Get it again.")
        }
        DesignFileError::MediaType(_) => {
            (415, "unsupported_type", "Replace that file in the design, then export again.")
        }
        DesignFileError::TooNew(_) => (422, "design_too_new", "Update Ferrocast, then import it again."),
        DesignFileError::Invalid(_) => {
            (422, "invalid_design", "Ask whoever shared it to open and save it in Ferrocast, then export again.")
        }
        DesignFileError::TooLarge(_) => {
            (413, "too_large", "Remove large videos from the design, then export it again.")
        }
    };
    EngineError::Refused { status, code, message, hint: hint.into(), retry_after: None }
}

fn short(name: &str, max: usize) -> String {
    name.trim().chars().take(max).collect::<String>().trim_end().to_string()
}

pub(crate) fn unique_overlay_name(existing: &[Overlay], raw: &str) -> String {
    let base = short(raw, 60);
    let base = if base.is_empty() { "Overlay".to_string() } else { base };
    let taken = |cand: &str| {
        let lower = cand.to_lowercase();
        existing.iter().any(|o| o.name.to_lowercase() == lower)
    };
    if !taken(&base) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let suffix = format!(" {n}");
        let prefix = short(&base, 60usize.saturating_sub(suffix.chars().count()));
        let cand = format!("{prefix}{suffix}");
        if !taken(&cand) {
            return cand;
        }
        n += 1;
    }
}

fn sanitize_builtins(list: Vec<Design>) -> Vec<Design> {
    let mut ok = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for mut d in list {
        d.built_in = true;
        if !d.id.starts_with(BUILTIN_PREFIX) || !seen.insert(d.id.clone()) {
            tracing::warn!(id = %d.id, "skipped a built-in design with a bad or repeated id");
            continue;
        }
        match d.canonicalize() {
            Ok(()) => ok.push(d),
            Err(e) => tracing::warn!(id = %d.id, error = %e, "skipped a broken built-in design"),
        }
    }
    ok
}

impl Engine {
    /// Loads the shipped offline built-in fallback catalogue (`designs/default-alert.json`, or
    /// `designs/catalog.json` during transition). Anything that isn't a valid built-in is skipped.
    pub async fn set_builtin_designs(&self, list: Vec<Design>) {
        let ok = Arc::new(sanitize_builtins(list));
        *self.inner.shipped_builtins.write().unwrap_or_else(|p| p.into_inner()) = ok.clone();
        *self.inner.builtins.write().unwrap_or_else(|p| p.into_inner()) = ok;
        self.refresh_active_design().await;
    }

    pub(crate) fn shipped_builtin_designs(&self) -> Arc<Vec<Design>> {
        self.inner.shipped_builtins.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) async fn apply_catalog_snapshot(
        &self,
        list: Vec<Design>,
        pulled: Vec<crate::store_catalog::PulledItem>,
    ) {
        let _guard = self.inner.alert_design_lock.lock().await;
        let mut ok = sanitize_builtins(list);
        ok.retain(|d| d.id == DEFAULT_ALERT || !pulled.iter().any(|p| p.id == d.id));
        let old_builtins = self.builtin_designs();
        let old_pulled = self.pulled_items();

        let active = self.db(repo::designs::active_alert).await.ok().flatten();
        let existing_pinned = self.raw_pinned_builtin_alert().await;
        let drop_pinned =
            existing_pinned.as_ref().is_some_and(|p| p.id != DEFAULT_ALERT && pulled.iter().any(|x| x.id == p.id));
        let next_pin = active.as_deref().filter(|id| id.starts_with(BUILTIN_PREFIX)).and_then(|active_id| {
            if active_id != DEFAULT_ALERT && pulled.iter().any(|p| p.id == active_id) {
                return None;
            }
            ok.iter()
                .find(|d| d.id == active_id && d.kind() == DesignKind::Alert)
                .or_else(|| old_builtins.iter().find(|d| d.id == active_id && d.kind() == DesignKind::Alert))
                .cloned()
        });
        if let Some(pin) = next_pin {
            if existing_pinned.as_ref() != Some(&pin) {
                let _ = self.db(move |s| repo::settings::set(s, PINNED_BUILTIN_ALERT_KEY, &pin)).await;
            }
        } else if drop_pinned
            || active.as_deref().is_some_and(|id| id != DEFAULT_ALERT && pulled.iter().any(|p| p.id == id))
        {
            let _ = self.db(|s| repo::settings::delete(s, PINNED_BUILTIN_ALERT_KEY)).await;
        }

        let builtins_changed = *old_builtins != ok;
        let pulled_changed = *old_pulled != pulled;
        if builtins_changed {
            *self.inner.builtins.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(ok);
        }
        if pulled_changed {
            *self.inner.pulled_items.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(pulled);
        }
        if builtins_changed || pulled_changed {
            self.refresh_active_design().await;
        }
    }

    pub(crate) fn pulled_items(&self) -> Arc<Vec<crate::store_catalog::PulledItem>> {
        self.inner.pulled_items.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(crate) fn pulled_reason(&self, id: &str) -> Option<String> {
        if id == DEFAULT_ALERT {
            return None;
        }
        self.pulled_items().iter().find(|p| p.id == id).map(|p| crate::store_catalog::pulled_reason_text(&p.reason))
    }

    async fn raw_pinned_builtin_alert(&self) -> Option<Design> {
        let val: Option<serde_json::Value> =
            self.db(|s| repo::settings::get(s, PINNED_BUILTIN_ALERT_KEY)).await.ok().flatten();
        let val = val?;
        let mut d: Design = match serde_json::from_value(val) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "ignoring unreadable pinned_builtin_alert");
                return None;
            }
        };
        if !d.built_in
            || !d.id.starts_with(BUILTIN_PREFIX)
            || d.kind() != DesignKind::Alert
            || d.canonicalize().is_err()
        {
            return None;
        }
        Some(d)
    }

    async fn pinned_builtin_alert(&self) -> Option<Design> {
        let d = self.raw_pinned_builtin_alert().await?;
        if d.id != DEFAULT_ALERT && self.pulled_reason(&d.id).is_some() {
            return None;
        }
        Some(d)
    }

    pub(crate) async fn pin_builtin_alert_setting(&self, design: Option<&Design>) {
        match design {
            Some(d) if d.built_in && d.id.starts_with(BUILTIN_PREFIX) && d.kind() == DesignKind::Alert => {
                let d = d.clone();
                let _ = self.db(move |s| repo::settings::set(s, PINNED_BUILTIN_ALERT_KEY, &d)).await;
            }
            _ => {
                let _ = self.db(|s| repo::settings::delete(s, PINNED_BUILTIN_ALERT_KEY)).await;
            }
        }
    }

    /// Returns the pulled reason if `id` is pulled directly or resolves to a pulled Store item
    /// (`store_installs.item_id`) or pulled upstream source (`origin.source`).
    pub(crate) async fn is_design_pulled(&self, id: &str) -> Option<String> {
        if id == DEFAULT_ALERT {
            return None;
        }
        if let Some(reason) = self.pulled_reason(id) {
            return Some(reason);
        }
        if id.starts_with(BUILTIN_PREFIX) {
            return None;
        }
        let pulled = self.pulled_items();
        if pulled.is_empty() {
            return None;
        }
        let did = id.to_string();
        let matched = self
            .db(move |s| match repo::store_catalog::design_and_item(s, &did) {
                Ok((d, item)) => Ok(item.or(d.origin.source)),
                Err(StoreError::NotFound(_)) => {
                    let installs = repo::store_catalog::list_installs(s)?;
                    Ok(installs.into_iter().find(|r| r.design_ids.iter().any(|d| d == &did)).map(|r| r.item_id))
                }
                Err(e) => Err(e),
            })
            .await
            .ok()
            .flatten()?;
        if matched == DEFAULT_ALERT {
            return None;
        }
        pulled.iter().find(|p| p.id == matched).map(|p| crate::store_catalog::pulled_reason_text(&p.reason))
    }

    pub(crate) async fn check_design_not_pulled(&self, id: &str) -> Result<(), EngineError> {
        if let Some(reason) = self.is_design_pulled(id).await {
            return Err(crate::store_catalog::pulled_error(&reason));
        }
        Ok(())
    }

    pub fn builtin_designs(&self) -> Arc<Vec<Design>> {
        self.inner.builtins.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn builtin(&self, id: &str) -> Option<Design> {
        self.builtin_designs().iter().find(|d| d.id == id).cloned()
    }

    /// Built-ins first (catalogue order), then the streamer's own, newest first.
    pub async fn designs(&self, kind: Option<DesignKind>) -> Result<Vec<Design>, EngineError> {
        let mine = self.db(repo::designs::list).await?;
        Ok(self.builtin_designs().iter().cloned().chain(mine).filter(|d| kind.is_none_or(|k| d.kind() == k)).collect())
    }

    pub async fn design(&self, id: &str) -> Result<Design, EngineError> {
        if let Some(d) = self.builtin(id) {
            return Ok(d);
        }
        if id.starts_with(BUILTIN_PREFIX) {
            if self.pulled_reason(id).is_none()
                && let Some(pinned) = self.pinned_builtin_alert().await
                && pinned.id == id
            {
                return Ok(pinned);
            }
            return Err(EngineError::NotFound("design"));
        }
        let did = id.to_string();
        self.db(move |s| repo::designs::get(s, &did)).await.map_err(|e| match e {
            EngineError::Store(StoreError::NotFound(what)) => EngineError::NotFound(what),
            other => other,
        })
    }

    /// Saves a new design as the streamer's own: fresh id, never built-in or branded.
    pub async fn create_design(&self, d: Design) -> Result<Design, EngineError> {
        let kind = match d.origin.kind {
            OriginKind::Duplicate | OriginKind::AssetPack | OriginKind::Scratch => d.origin.kind,
            OriginKind::BuiltIn | OriginKind::Import => OriginKind::Scratch,
        };
        let from = d.origin.from.as_deref().map(|f| short(f, 120));
        let mine = d.into_user(ferrocast_store::new_id(), Origin { kind, from, source: None }, now().0);
        let saved = mine.clone();
        self.db(move |s| repo::designs::insert(s, &saved)).await.map_err(|e| match e {
            EngineError::Store(s) => store_err(s),
            other => other,
        })
    }

    pub async fn update_design(&self, id: &str, d: Design) -> Result<Design, EngineError> {
        self.update_design_if(id, d, None).await
    }

    /// Saves an edit. With `base_updated_at` (the `updated_at` the editor loaded) a design that
    /// changed since is refused with 409 `design_changed` and nothing is written, so a stale
    /// screen can't silently undo another screen's save. Without it, the save always lands.
    pub async fn update_design_if(
        &self,
        id: &str,
        mut d: Design,
        base_updated_at: Option<i64>,
    ) -> Result<Design, EngineError> {
        if id.starts_with(BUILTIN_PREFIX) {
            return Err(built_in_refusal("changed"));
        }
        d.id = id.to_string();
        d.pro = false;
        if d.built_in || d.branded {
            return Err(EngineError::Invalid("branded: only built-in designs carry the Ferrocast mark.".into()));
        }
        d.schema = d.required_schema();
        // Hold config_lock across DB save, active_design update, and following overlay refreshes so
        // no concurrent rule/design change can interleave and leave overlays out of sync.
        let _one_at_a_time = self.config_lock().await;
        let saved = self.db(move |s| repo::designs::update_if_unchanged(s, &d, base_updated_at)).await.map_err(
            |e| match e {
                EngineError::Store(StoreError::Changed(_)) => design_changed(),
                EngineError::Store(s) => store_err(s),
                other => other,
            },
        )?;
        self.refresh_active_design().await;
        self.refresh_following_locked(&saved).await;
        Ok(saved)
    }

    /// Overlays made from `design` that still follow it get its new layout (their URLs stay).
    async fn refresh_following_locked(&self, design: &Design) {
        if let Err(e) = self.refresh_following_checked_locked(design).await {
            tracing::warn!(error = %e, design = %design.id, "overlays couldn't follow their design");
        }
    }

    /// The same, saying so when an overlay couldn't be read or refreshed (every one is still tried).
    /// The caller holds `config_lock`.
    async fn refresh_following_checked_locked(&self, design: &Design) -> Result<(), EngineError> {
        let scenes: Vec<&ferrocast_core::design::Scene> = match &design.content {
            DesignContent::Theme(t) => t.scenes.iter().collect(),
            DesignContent::Scene(s) => vec![s],
            _ => return Ok(()),
        };
        let list = self.db(repo::overlays::list).await?;
        let mut first: Option<EngineError> = None;
        for o in list {
            let Some(link) = o.design.as_ref().filter(|d| d.follows && d.id == design.id) else { continue };
            let Some(scene) = scenes.iter().find(|s| s.key == link.scene) else { continue };
            if let Err(e) = self.place_scene(design, scene, &o.name, Some(&o.id)).await {
                tracing::warn!(error = %e, overlay = %o.id, "an overlay couldn't follow its design");
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// "Follow the theme again": the overlay takes its design's layout and follows it.
    pub async fn follow_design(&self, overlay_id: &str) -> Result<OverlayView, EngineError> {
        let o = self.overlay(overlay_id).await?;
        let Some(link) = o.design.clone() else {
            return Err(EngineError::Invalid("design: this overlay wasn't made from a design.".into()));
        };
        self.check_design_not_pulled(&link.id).await?;
        let design = self.design(&link.id).await?;
        let scene = match &design.content {
            DesignContent::Theme(t) => t.scenes.iter().find(|s| s.key == link.scene).cloned(),
            DesignContent::Scene(s) => Some(s.clone()),
            _ => None,
        }
        .ok_or_else(|| EngineError::Invalid("design: that screen isn't in the design any more.".into()))?;
        let _one_at_a_time = self.config_lock().await;
        self.place_scene(&design, &scene, &o.name, Some(&o.id)).await
    }

    /// Deletes a Store-managed design row under `alert_design_lock`, resetting or clearing DB
    /// `active_alert` when it still matches `did`. Returns `true` when a non-pulled active alert
    /// was cleared to `None` so callers can record `cleared_active_alert`.
    pub(crate) async fn delete_store_design(&self, did: &str, item_pulled: bool) -> Result<bool, EngineError> {
        let _guard = self.inner.alert_design_lock.lock().await;
        let raw_active = self.db(repo::designs::active_alert).await?;
        let mut reset_pulled = false;
        let mut clear_active = false;
        if raw_active.as_deref() == Some(did) {
            if item_pulled || self.is_design_pulled(did).await.is_some() {
                reset_pulled = true;
            } else if self.active_alert_design().await?.as_deref() == Some(did) {
                clear_active = true;
            }
        }
        let id = did.to_string();
        match self.db(move |s| repo::designs::delete(s, &id)).await {
            Ok(()) | Err(EngineError::Store(StoreError::NotFound(_))) => {}
            Err(e) => return Err(e),
        }
        if reset_pulled {
            self.reset_pulled_active_alert_to_default_locked().await?;
            return Ok(false);
        }
        if clear_active {
            self.set_active_alert_design_locked(None).await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn reset_pulled_active_alert_to_default_locked(&self) -> Result<(), EngineError> {
        self.db(|s| repo::designs::set_active_alert(s, Some(DEFAULT_ALERT))).await?;
        let pin = self.builtin(DEFAULT_ALERT);
        self.pin_builtin_alert_setting(pin.as_ref()).await;
        self.refresh_active_design().await;
        Ok(())
    }

    pub async fn delete_design(&self, id: &str) -> Result<(), EngineError> {
        if id.starts_with(BUILTIN_PREFIX) {
            return Err(built_in_refusal("deleted"));
        }
        let _guard = self.inner.alert_design_lock.lock().await;
        let raw_active = self.db(repo::designs::active_alert).await?;
        let is_raw_active = raw_active.as_deref() == Some(id);
        let is_pulled = is_raw_active && self.is_design_pulled(id).await.is_some();
        if is_raw_active && !is_pulled {
            return Err(EngineError::Refused {
                status: 409,
                code: "in_use",
                message: "Your alerts play with this design.".into(),
                hint: "Pick another alert design in the gallery first, then delete this one.".into(),
                retry_after: None,
            });
        }
        let did = id.to_string();
        self.db(move |s| repo::designs::delete(s, &did)).await?;
        if is_pulled {
            self.reset_pulled_active_alert_to_default_locked().await?;
        }
        Ok(())
    }

    /// The streamer's own copy of any design, without branding. A theme's built-in alert
    /// design is copied along, so using the copy never brings the mark back.
    pub async fn duplicate_design(&self, id: &str, name: Option<&str>) -> Result<Design, EngineError> {
        self.check_design_not_pulled(id).await?;
        let (source, owning_item_id) = if id.starts_with(BUILTIN_PREFIX) {
            (self.design(id).await?, None)
        } else {
            let did = id.to_string();
            self.db(move |s| repo::store_catalog::design_and_item(s, &did)).await.map_err(|e| match e {
                EngineError::Store(StoreError::NotFound(what)) => EngineError::NotFound(what),
                other => other,
            })?
        };
        if let Some(ref item_id) = owning_item_id
            && let Some(reason) = self.pulled_reason(item_id)
        {
            return Err(crate::store_catalog::pulled_error(&reason));
        }
        let name = name.map(|n| short(n, ferrocast_core::design::MAX_NAME)).filter(|n| !n.is_empty());
        let mut copy = source.clone();
        copy.name = name.unwrap_or_else(|| short(&format!("{} copy", source.name), ferrocast_core::design::MAX_NAME));
        if let DesignContent::Theme(t) = &mut copy.content
            && let Some(alert_id) = t.alert_design.clone()
            && alert_id.starts_with(BUILTIN_PREFIX)
        {
            t.alert_design = match self.builtin(&alert_id) {
                Some(a) => Some(Box::pin(self.duplicate_design(&a.id, None)).await?.id),
                None => None,
            };
        }
        let origin_source = if source.built_in {
            Some(source.id.clone())
        } else {
            owning_item_id.or_else(|| source.origin.source.clone())
        };
        let origin =
            Origin { kind: OriginKind::Duplicate, from: Some(short(&source.name, 120)), source: origin_source };
        let mine = copy.into_user(ferrocast_store::new_id(), origin, now().0);
        let saved = mine.clone();
        self.db(move |s| repo::designs::insert(s, &saved)).await.map_err(|e| match e {
            EngineError::Store(s) => store_err(s),
            other => other,
        })
    }

    /// The alert design in use. A soft-removed built-in keeps playing via `pinned_builtin_alert`;
    /// a pulled or older removed built-in (or a user/installed design whose item/source was pulled)
    /// reads as Sparky peeks without rewriting the stored setting.
    pub async fn active_alert_design(&self) -> Result<Option<String>, EngineError> {
        let saved = self.db(repo::designs::active_alert).await?;
        let Some(id) = saved else {
            return Ok(None);
        };
        if id.starts_with(BUILTIN_PREFIX) {
            if id != DEFAULT_ALERT && self.pulled_reason(&id).is_some() {
                return Ok(Some(DEFAULT_ALERT.to_string()));
            }
            if self.builtin(&id).is_some() {
                return Ok(Some(id));
            }
            if let Some(pinned) = self.pinned_builtin_alert().await
                && pinned.id == id
            {
                return Ok(Some(id));
            }
            return Ok(Some(self.live_alert_id(&id)));
        }
        if self.is_design_pulled(&id).await.is_some() {
            return Ok(Some(DEFAULT_ALERT.to_string()));
        }
        Ok(Some(id))
    }

    pub(crate) fn live_alert_id(&self, id: &str) -> String {
        if id.starts_with(BUILTIN_PREFIX) && id != DEFAULT_ALERT && self.pulled_reason(id).is_some() {
            return DEFAULT_ALERT.to_string();
        }
        let all = self.builtin_designs();
        ferrocast_core::design::live_alert_id(id, !all.is_empty(), |i| all.iter().any(|d| d.id == i))
    }

    /// Picks the alert design every alert plays with (`None`: the rules' own look).
    pub async fn set_active_alert_design(&self, id: Option<&str>) -> Result<Option<String>, EngineError> {
        let _guard = self.inner.alert_design_lock.lock().await;
        self.set_active_alert_design_locked(id).await
    }

    async fn set_active_alert_design_locked(&self, id: Option<&str>) -> Result<Option<String>, EngineError> {
        let mut pinned: Option<Design> = None;
        if let Some(id) = id {
            self.check_design_not_pulled(id).await?;
            let d = self.design(id).await?;
            if d.kind() != DesignKind::Alert {
                return Err(EngineError::Invalid(format!(
                    "design_id: \"{}\" is a {} design; pick an alert design.",
                    short(&d.name, 40),
                    d.kind().key()
                )));
            }
            if id.starts_with(BUILTIN_PREFIX) {
                pinned = Some(d);
            }
        }
        let value = id.map(str::to_string);
        let v = value.clone();
        self.db(move |s| repo::designs::set_active_alert(s, v.as_deref())).await?;
        self.pin_builtin_alert_setting(pinned.as_ref()).await;
        self.refresh_active_design().await;
        Ok(value)
    }

    /// Re-reads the alert design in use into memory (the pipeline looks at it per alert).
    pub(crate) async fn refresh_active_design(&self) {
        let id = self.active_alert_design().await.ok().flatten();
        let design = match id {
            Some(id) => self.design(&id).await.ok().filter(|d| d.kind() == DesignKind::Alert),
            None => None,
        };
        self.state_mut().active_design = design;
    }

    /// The design a test alert should use instead of the active one, once.
    pub(crate) fn take_test_design(&self, event: &ferrocast_core::event::Event) -> Option<Design> {
        let key = event.source_id.as_deref()?.split('#').next()?;
        if !key.starts_with("design-test-") || event.origin != ferrocast_core::event::Origin::Test {
            return None;
        }
        self.inner.test_designs.lock().unwrap_or_else(|p| p.into_inner()).remove(key)
    }

    pub(crate) fn put_test_design(&self, key: &str, d: Design) {
        let mut map = self.inner.test_designs.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() > 50 {
            map.clear();
        }
        map.insert(key.to_string(), d);
    }

    /// "Use": an alert design starts playing alerts; a theme or scene becomes overlays (or
    /// replaces the layout of the one picked, keeping its URL); a widget design adds that
    /// widget to the overlay picked.
    pub async fn use_design(&self, id: &str, req: UseRequest) -> Result<UseResult, EngineError> {
        self.check_design_not_pulled(id).await?;
        let design = self.design(id).await?;
        let _one_at_a_time = self.config_lock().await;
        let mut changed = Vec::new();
        let mut alert_design = self.active_alert_design().await?;
        match &design.content {
            DesignContent::Alert(_) => {
                drop(_one_at_a_time);
                alert_design = self.set_active_alert_design(Some(&design.id)).await?;
                return Ok(UseResult { alert_design, overlays: changed });
            }
            DesignContent::Theme(t) => {
                let scenes: Vec<_> = if req.scenes.is_empty() {
                    t.scenes.iter().collect()
                } else {
                    let picked: Vec<_> = t.scenes.iter().filter(|s| req.scenes.contains(&s.key)).collect();
                    if picked.len() != req.scenes.len() {
                        return Err(EngineError::Invalid("scenes: one of those scenes isn't in this theme.".into()));
                    }
                    picked
                };
                if req.overlay_id.is_some() && scenes.len() != 1 {
                    return Err(EngineError::Invalid(
                        "overlay_id: pick one scene to put on an existing overlay.".into(),
                    ));
                }
                for scene in scenes {
                    let name = short(&format!("{} ({})", scene.name, design.name), 60);
                    changed.push(self.place_scene(&design, scene, &name, req.overlay_id.as_deref()).await?);
                }
                let theme_alert = match t.alert_design.as_deref() {
                    Some(a) if self.is_design_pulled(a).await.is_some() => Some(DEFAULT_ALERT.to_string()),
                    Some(a) => Some(self.live_alert_id(a)),
                    None => None,
                };
                if req.alert_style.unwrap_or(true)
                    && let Some(a) = theme_alert
                    && self.design(&a).await.is_ok_and(|d| d.kind() == DesignKind::Alert)
                {
                    drop(_one_at_a_time);
                    alert_design = self.set_active_alert_design(Some(&a)).await?;
                }
            }
            DesignContent::Scene(scene) => {
                let name = short(&design.name, 60);
                changed.push(self.place_scene(&design, scene, &name, req.overlay_id.as_deref()).await?);
            }
            DesignContent::Widget(w) => {
                let Some(oid) = req.overlay_id.as_deref() else {
                    return Err(EngineError::Invalid("overlay_id: pick the overlay to add this widget to.".into()));
                };
                let mut o = self.overlay(oid).await?;
                if o.widgets.len() >= MAX_WIDGETS {
                    return Err(EngineError::Conflict(format!(
                        "That overlay already has {MAX_WIDGETS} widgets, the most one can hold. Remove one first."
                    )));
                }
                let (ww, hh) = (w.w.min(o.width), w.h.min(o.height));
                let n = (1..).find(|i| !o.widgets.iter().any(|x| x.id == format!("{}-{i}", w.widget_key())));
                let wid = format!("{}-{}", w.widget_key(), n.unwrap_or(1));
                o.widgets.push(Widget::new(
                    &wid,
                    w.widget,
                    ((o.width - ww) / 2, (o.height - hh) / 2, ww, hh),
                    w.config_with_style(&design.id, design.branded),
                ));
                changed.push(self.update_overlay(o).await?);
            }
        }
        Ok(UseResult { alert_design, overlays: changed })
    }

    pub(crate) async fn place_scene(
        &self,
        design: &Design,
        scene: &ferrocast_core::design::Scene,
        name: &str,
        overlay_id: Option<&str>,
    ) -> Result<OverlayView, EngineError> {
        let mut layers = scene.layers.clone();
        if !design.branded {
            layers.retain(|l| !is_brand_layer(l));
        }
        let link =
            DesignRef { id: design.id.clone(), scene: scene.key.clone(), branded: design.branded, follows: true };
        match overlay_id {
            Some(oid) => {
                let mut o = self.overlay(oid).await?;
                o.width = scene.width;
                o.height = scene.height;
                o.widgets = layers;
                o.design = Some(link);
                let o2 = o.clone();
                let saved = self.db(move |s| repo::overlays::update(s, &o2)).await?;
                let view = self.overlay_view(&saved);
                self.push_config(&saved).await;
                Ok(view)
            }
            None => {
                let mut o = Overlay { widgets: layers, ..scene.as_overlay("new", Some(link)) };
                let raw = name.to_string();
                let made = self
                    .db(move |s| {
                        let existing = repo::overlays::list(s)?;
                        o.name = unique_overlay_name(&existing, &raw);
                        repo::overlays::create_from(s, o)
                    })
                    .await?;
                Ok(self.overlay_view(&made))
            }
        }
    }

    /// Checks an overlay edit against the built-in designs it uses: a built-in keeps its
    /// small Ferrocast mark, on the overlay and on any widget styled by a built-in widget design.
    pub(crate) fn check_branding(&self, current: &Overlay, edited: &Overlay) -> Result<(), EngineError> {
        let keep_mark = || EngineError::Refused {
            status: 409,
            code: "branding",
            message: "This overlay uses a built-in design, which keeps its small Ferrocast mark.".into(),
            hint: "Duplicate the design in the gallery to make an unbranded copy, then use that.".into(),
            retry_after: None,
        };
        if current.design.as_ref().is_some_and(|d| d.branded) && current.has_brand_layer() && !edited.has_brand_layer()
        {
            return Err(keep_mark());
        }
        let builtins = self.builtin_designs();
        for w in &edited.widgets {
            let Some(did) = w.config.get("design_id").and_then(serde_json::Value::as_str) else { continue };
            let Some(b) = builtins.iter().find(|d| d.id == did) else { continue };
            if b.branded && w.config.get("branded").and_then(serde_json::Value::as_bool) != Some(true) {
                return Err(keep_mark());
            }
        }
        Ok(())
    }

    /// Writes a design (and its theme's own alert design) as a `.ferrodesign` file.
    pub async fn export_design(&self, id: &str, out: &Path) -> Result<designfile::Manifest, EngineError> {
        if id.starts_with(BUILTIN_PREFIX) {
            return Err(built_in_refusal("exported"));
        }
        let design = self.design(id).await?;
        let companion = match &design.content {
            DesignContent::Theme(t) => match &t.alert_design {
                Some(a) if !a.starts_with(BUILTIN_PREFIX) => self.design(a).await.ok(),
                _ => None,
            },
            _ => None,
        };
        let out = out.to_path_buf();
        self.db(move |s| {
            designfile::export(s, &design, companion.as_ref(), &out, env!("CARGO_PKG_VERSION")).map_err(|e| match e {
                designfile::Error::Store(s) => s,
                designfile::Error::File(f) => StoreError::Conflict(f.to_string()),
            })
        })
        .await
    }

    /// Imports a `.ferrodesign` as new designs of the streamer's own.
    pub async fn import_design_file(&self, path: &Path) -> Result<designfile::ImportReport, EngineError> {
        self.import_design_file_over(path, Vec::new()).await
    }

    /// Imports a `.ferrodesign`; a design in it that matches one of `existing` replaces it in
    /// place (the id stays), and what points at it is refreshed (the alert design in use, and
    /// overlays that follow it).
    pub(crate) async fn import_design_file_over(
        &self,
        path: &Path,
        existing: Vec<ferrocast_core::design::Design>,
    ) -> Result<designfile::ImportReport, EngineError> {
        let p = path.to_path_buf();
        let store = self.store();
        let report = tokio::task::spawn_blocking(move || designfile::import_into(&store, &p, &existing))
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))?
            .map_err(|e| match e {
                designfile::Error::File(f) => design_file_error(f),
                designfile::Error::Store(s) => EngineError::from(s),
            })?;
        Ok(report)
    }

    /// After designs were replaced in place: the alert design in use and the overlays that follow
    /// them take the new content.
    pub(crate) async fn refresh_after_replace(&self, designs: &[Design], ids: &[String]) -> Result<(), EngineError> {
        if ids.is_empty() {
            return Ok(());
        }
        let _one_at_a_time = self.config_lock().await;
        self.refresh_active_design().await;
        let mut first: Option<EngineError> = None;
        for d in designs.iter().filter(|d| ids.contains(&d.id)) {
            if let Err(e) = self.refresh_following_checked_locked(d).await {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Overlays with a layer that uses a library file (so deleting it can say where it's used).
    pub async fn overlays_using_media(&self, media_id: &str) -> Result<Vec<String>, EngineError> {
        let all = self.db(repo::overlays::list).await?;
        Ok(all.into_iter().filter(|o| o.uses_media(media_id)).map(|o| o.name).collect())
    }

    /// Designs that use a library file (so deleting it can say where it's used).
    pub async fn designs_using_media(&self, media_id: &str) -> Result<Vec<String>, EngineError> {
        let mine = self.db(repo::designs::list).await?;
        Ok(mine.into_iter().filter(|d| d.media_ids().iter().any(|m| m == media_id)).map(|d| d.name).collect())
    }
}

trait WidgetKey {
    fn widget_key(&self) -> &'static str;
}

impl WidgetKey for ferrocast_core::design::WidgetContent {
    fn widget_key(&self) -> &'static str {
        use ferrocast_core::overlay::WidgetKind as K;
        match self.widget {
            K::Alerts => "alerts",
            K::Chat => "chat",
            K::Events => "events",
            K::Goal => "goal",
            K::Label => "label",
            K::Viewers => "viewers",
            K::Poll => "poll",
            K::Giveaway => "giveaway",
            K::EndCredits => "end_credits",
            K::EmoteWall => "emote_wall",
            K::ChatHighlight => "chat_highlight",
            K::Counter => "counter",
            K::Layer => "layer",
        }
    }
}

/// Test alerts that asked for a design, by event id (consumed once).
pub(crate) type TestDesigns = HashMap<String, Design>;

#[cfg(test)]
#[path = "designs_tests.rs"]
mod tests;
