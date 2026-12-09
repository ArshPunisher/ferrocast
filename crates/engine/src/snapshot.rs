//! What an overlay receives first (API.md §6 `snapshot`) and overlay CRUD for the API.

use ferrocast_core::overlay::{self, Overlay, Preset, WidgetKind};
use ferrocast_store::{StoreError, repo};
use serde::Serialize;
use serde_json::{Value, json};

use crate::frames::{Audience, OverlayFrame};
use crate::{Engine, EngineError, platform_key};

/// An overlay as the dashboard sees it: the URL instead of the bare token.
#[derive(Debug, Clone, Serialize)]
pub struct OverlayView {
    pub id: String,
    pub name: String,
    pub url: String,
    pub width: i32,
    pub height: i32,
    pub widgets: Vec<ferrocast_core::overlay::Widget>,
    pub updated_at: i64,
    /// The gallery design it was made from (API.md §4 Designs).
    pub design: Option<ferrocast_core::overlay::DesignRef>,
}

const ALERTABLE: [&str; 7] = ["follow", "subscription", "gift_batch", "platform_gift", "paid_message", "tip", "raid"];

impl Engine {
    pub fn overlay_view(&self, o: &Overlay) -> OverlayView {
        OverlayView {
            id: o.id.clone(),
            name: o.name.clone(),
            // "Use cloud overlays" (docs/CLOUD.md §1.1): the synced overlay's cloud URL.
            url: self.cloud_url_for(&o.id).unwrap_or_else(|| format!("{}/o/{}/", self.base_url(), o.token)),
            width: o.width,
            height: o.height,
            widgets: ferrocast_core::overlay::safe_render_widgets(&o.widgets),
            updated_at: o.updated_at,
            design: o.design.clone(),
        }
    }

    pub async fn overlays(&self) -> Result<Vec<OverlayView>, EngineError> {
        let list = self.db(repo::overlays::list).await?;
        Ok(list.iter().map(|o| self.overlay_view(o)).collect())
    }

    pub async fn overlay(&self, id: &str) -> Result<Overlay, EngineError> {
        let oid = id.to_string();
        self.db(move |s| repo::overlays::get(s, &oid)).await
    }

    pub async fn create_overlay(&self, name: &str, preset: Preset) -> Result<OverlayView, EngineError> {
        let n = name.to_string();
        let o = self.db(move |s| repo::overlays::create(s, &n, preset)).await?;
        Ok(self.overlay_view(&o))
    }

    /// Creates an overlay at a chosen size and/or as a scaled copy of another one.
    ///
    /// - `size` is `(width, height)`, both or neither; it must be 320×180 to 7680×4320 (400).
    /// - `copy_from` copies that overlay's widgets and layers, scaled to `size` (its own size
    ///   when `size` is `None`); an unknown id is a 404. `preset` is ignored then.
    /// - Without a copy, `preset`'s widgets are scaled from 1920×1080 to `size`.
    ///
    /// With neither `size` nor `copy_from` this is exactly [`Engine::create_overlay`].
    pub async fn create_overlay_with(
        &self,
        name: &str,
        preset: Preset,
        size: Option<(i32, i32)>,
        copy_from: Option<&str>,
    ) -> Result<OverlayView, EngineError> {
        if size.is_none() && copy_from.is_none() {
            return self.create_overlay(name, preset).await;
        }
        if let Some((w, h)) = size {
            overlay::check_size(w, h).map_err(|e| EngineError::Invalid(e.to_string()))?;
        }
        let name = name.to_string();
        let draft = match copy_from {
            Some(id) => {
                let source = self.overlay(id).await.map_err(|e| match e {
                    EngineError::Store(StoreError::NotFound(_)) | EngineError::NotFound(_) => EngineError::Missing {
                        code: "overlay_not_found",
                        message: "The overlay to copy doesn't exist.",
                        hint: "Pick one from your overlays list; it may have been deleted.",
                    },
                    other => other,
                })?;
                overlay::copy_overlay(&source, &name, size)
            }
            None => {
                let (width, height) = size.unwrap_or((1920, 1080));
                Overlay {
                    id: String::new(),
                    name,
                    token: String::new(),
                    width,
                    height,
                    widgets: overlay::preset_widgets_for(preset, width, height),
                    updated_at: 0,
                    design: None,
                }
            }
        };
        let o = self.db(move |s| repo::overlays::create_from(s, draft)).await?;
        Ok(self.overlay_view(&o))
    }

    /// Saves an edited overlay and pushes the new layout to its open pages. A built-in
    /// design's mark can't be edited away (`check_branding`).
    pub async fn update_overlay(&self, mut o: Overlay) -> Result<OverlayView, EngineError> {
        o.canonicalize().map_err(|e| EngineError::Invalid(e.to_string()))?;
        let current = self.overlay(&o.id).await?;
        self.check_branding(&current, &o)?;
        // Whether it follows its design is the engine's to say: a changed layout stops it.
        let hand_edited = o.widgets != current.widgets || (o.width, o.height) != (current.width, current.height);
        if let (Some(d), Some(cur)) = (o.design.as_mut(), current.design.as_ref()) {
            d.follows = cur.follows && cur.id == d.id && !hand_edited;
        } else if let Some(d) = o.design.as_mut() {
            d.follows = false;
        }
        let saved = self.db(move |s| repo::overlays::update(s, &o)).await?;
        let view = self.overlay_view(&saved);
        self.push_config(&saved).await;
        self.push_overlay_labels_for(&saved).await;
        Ok(view)
    }

    /// Renames an overlay (Theme in OBS when switching theme); its layout and URL stay.
    pub(crate) async fn rename_overlay(&self, id: &str, name: &str) -> Result<OverlayView, EngineError> {
        let mut o = self.overlay(id).await?;
        o.name = name.to_string();
        let saved = self.db(move |s| repo::overlays::update(s, &o)).await?;
        self.push_config(&saved).await;
        Ok(self.overlay_view(&saved))
    }

    /// Sends an overlay's new layout (and initial widget state for newly added interactive
    /// widgets) to its open pages.
    pub(crate) async fn push_config(&self, o: &Overlay) {
        self.cloud_changed();
        let view = self.overlay_view(o);
        self.send_overlay(OverlayFrame::new(
            Audience::Overlay(o.id.clone()),
            self.next_seq(),
            "config",
            &view_public(&view),
        ));
        let mut patch = serde_json::Map::new();
        if o.widgets.iter().any(|w| w.kind == WidgetKind::EndCredits) {
            // After a restart the in-memory session is empty: send what the log rebuilds.
            let credits = match self.credits().await {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(%err, "couldn't rebuild the credits for an overlay edit");
                    self.state().session.credits.clone()
                }
            };
            patch.insert("credits".into(), json!(credits));
        }
        if o.widgets.iter().any(|w| w.kind == WidgetKind::ChatHighlight) {
            patch.insert("chat_highlight".into(), json!(self.chat_highlight()));
        }
        if o.widgets.iter().any(|w| w.kind == WidgetKind::Counter) {
            patch.insert("channel_totals".into(), json!(self.channel_totals()));
        }
        if !patch.is_empty() {
            self.send_overlay(OverlayFrame::new(
                Audience::Overlay(o.id.clone()),
                self.next_seq(),
                "state",
                &Value::Object(patch),
            ));
        }
    }

    pub async fn regenerate_overlay_url(&self, id: &str) -> Result<OverlayView, EngineError> {
        let oid = id.to_string();
        let o = self.db(move |s| repo::overlays::regenerate_token(s, &oid)).await?;
        // Pages still open on the old URL must stop at once.
        self.revoke(&o.id);
        Ok(self.overlay_view(&o))
    }

    pub async fn delete_overlay(&self, id: &str) -> Result<(), EngineError> {
        let oid = id.to_string();
        self.db(move |s| repo::overlays::delete(s, &oid)).await?;
        self.revoke(id);
        Ok(())
    }

    fn revoke(&self, overlay_id: &str) {
        self.send_overlay(OverlayFrame::new(
            Audience::Overlay(overlay_id.to_string()),
            self.next_seq(),
            "revoked",
            &json!({}),
        ));
    }

    pub async fn overlay_by_token(&self, token: &str) -> Result<Option<Overlay>, EngineError> {
        let t = token.to_string();
        self.db(move |s| repo::overlays::by_token(s, &t)).await
    }

    /// The first frame for an overlay page: layout plus current state, so nothing is blank.
    pub async fn overlay_snapshot(&self, o: &Overlay) -> Result<Value, EngineError> {
        let events = if o.wants_alerts() || o.widgets.iter().any(|w| w.kind == WidgetKind::Events) {
            let kinds: Vec<String> = ALERTABLE.iter().map(|s| s.to_string()).collect();
            let mut list = self
                .db(move |s| repo::events::recent_visible(s, None, 40, &kinds))
                .await?
                .into_iter()
                .map(|(_, e)| e)
                .collect::<Vec<_>>();
            // Same rule as the live path: only live events that could alert (a pending or
            // refunded tip, or a backfilled follow, never shows on stream).
            list.retain(|e| e.origin == ferrocast_core::event::Origin::Live && e.kind.is_alertable());
            list.truncate(25);
            list
        } else {
            Vec::new()
        };
        let cutoff = self.chat_cutoff();
        let chat: Vec<_> = if o.wants_chat() {
            let mut c: Vec<_> = self
                .db(|s| repo::events::recent_visible(s, None, 50, &["chat_message".to_string()]))
                .await?
                .into_iter()
                .map(|(_, e)| e)
                .filter(|e| e.occurred_at.0 >= cutoff)
                .collect();
            c.retain(|e| !e.source_id.as_deref().is_some_and(|id| self.is_hidden(e.platform, id)));
            c.reverse();
            c
        } else {
            Vec::new()
        };
        let mut events = events;
        events.reverse();
        let (labels, label_trains) = self.overlay_labels_and_trains(o).await;
        let (goals, viewers) = {
            let st = self.state();
            let viewers: serde_json::Map<String, Value> =
                st.viewers.iter().map(|(p, c)| (platform_key(*p).to_string(), json!(c))).collect();
            (st.goals.iter().map(ferrocast_core::goal::Goal::view).collect::<Vec<_>>(), viewers)
        };
        let has = |k: WidgetKind| o.widgets.iter().any(|w| w.kind == k);
        let credits = if has(WidgetKind::EndCredits) { Some(self.credits().await?) } else { None };
        let chat_highlight = if has(WidgetKind::ChatHighlight) { self.chat_highlight() } else { None };
        let channel_totals = if has(WidgetKind::Counter) { Some(self.channel_totals()) } else { None };
        let view = self.overlay_view(o);
        let links = self.resolved_links().await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, overlay_id = %o.id, "failed to load resolved links for snapshot; falling back to empty links");
            ferrocast_core::links::ResolvedLinks::default()
        });
        Ok(json!({
            "overlay": view_public(&view),
            "state": { "goals": goals, "labels": labels, "label_trains": label_trains, "viewers": viewers, "events": events, "chat": chat,
                       "poll": self.poll(), "giveaway": self.giveaway_card().await,
                       "credits": credits, "chat_highlight": chat_highlight, "channel_totals": channel_totals,
                       "show": self.show_overlay_state(), "music": self.music_now(),
                       "links": links },
        }))
    }
}

/// Overlay pages don't need to see their own URL (it contains the token).
fn view_public(v: &OverlayView) -> Value {
    json!({ "id": v.id, "name": v.name, "width": v.width, "height": v.height, "widgets": v.widgets,
            "updated_at": v.updated_at, "design": v.design })
}
