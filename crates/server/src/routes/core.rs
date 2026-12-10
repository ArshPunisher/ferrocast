//! Status, pairing, accounts, overlays, alerts, queue, events, goals and settings.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use ferrocast_core::alert::AlertRule;
use ferrocast_core::goal::{Goal, GoalView};
use ferrocast_core::links::account_url;
use ferrocast_core::overlay::{Overlay, Preset, Widget};
use ferrocast_store::{backup, repo};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{alert_platform, platform};
use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::extract::Body;

pub async fn status(State(app): State<AppState>) -> Json<Value> {
    let mut v = app.engine.status();
    v["version"] = json!(env!("CARGO_PKG_VERSION"));
    v["port"] = json!(app.guard.port);
    v["setup_done"] = json!(super::app::setup_done(&app).await);
    Json(v)
}

#[derive(Deserialize)]
pub struct PairBody {
    code: String,
}

pub async fn pair(State(app): State<AppState>, Body(b): Body<PairBody>) -> ApiResult<Json<Value>> {
    let token = app.sessions.pair(&b.code)?;
    Ok(Json(json!({ "token": token })))
}

pub async fn pair_code(State(app): State<AppState>) -> Json<Value> {
    let code = app.sessions.new_code();
    let expires_at = now_ms() + crate::auth::PAIR_TTL.as_millis() as i64;
    let (url, network) = pair_base(&app);
    // "Allow other devices" applies at the next start: until then the link only works here.
    let restart_needed = app.engine.settings().lan_access && !app.guard.lan;
    Json(json!({
        "code": code,
        "url": format!("{url}/app/#pair={code}"),
        "expires_at": expires_at,
        "lan": { "active": network, "restart_needed": restart_needed },
    }))
}

/// Where another device should open the dashboard: this computer's address on the local
/// network when LAN access is on (127.0.0.1 would mean the phone itself), else loopback.
/// The flag says whether the link works from another device.
fn pair_base(app: &AppState) -> (String, bool) {
    let base = app.engine.base_url();
    if !app.guard.lan {
        return (base, false);
    }
    match lan_ip() {
        Some(ip) => (format!("http://{ip}:{}", app.guard.port), true),
        None => (base, false),
    }
}

/// The address the OS would use to reach the internet. A UDP "connect" picks the route
/// without sending anything.
pub(crate) fn lan_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

fn now_ms() -> i64 {
    ferrocast_engine::now().0
}

pub async fn accounts(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    let list = app.engine.db(repo::settings::accounts).await?;
    let out: Vec<Value> = list
        .into_iter()
        .map(|a| {
            let url = account_url(&a.platform, &a.login, &a.user_id);
            json!({ "platform": a.platform, "name": a.display_name, "login": a.login, "url": url,
                         "avatar_url": a.avatar_url, "connected_at": a.connected_at, "scopes_ok": true })
        })
        .collect();
    Ok(Json(json!(out)))
}

pub async fn links(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.links().await?)))
}

pub async fn save_links(State(app): State<AppState>, Body(b): Body<Value>) -> ApiResult<Json<Value>> {
    let Some(patch) = b.as_object() else {
        return Err(ApiError::invalid("Links must be a JSON object."));
    };
    Ok(Json(json!(app.engine.patch_links(patch).await?)))
}

#[derive(Deserialize, Default)]
pub struct LabelsQuery {
    #[serde(default)]
    pub tz_offset_min: Option<i32>,
}

pub async fn labels(State(app): State<AppState>, Query(q): Query<LabelsQuery>) -> Json<Value> {
    Json(json!(app.engine.all_labels_for_offset(q.tz_offset_min.unwrap_or(0)).await))
}

pub async fn connect(State(app): State<AppState>, Path(p): Path<String>) -> ApiResult<Json<Value>> {
    let p = platform(&p)?;
    Ok(Json(json!(app.engine.connect_account(p).await?)))
}

pub async fn disconnect(State(app): State<AppState>, Path(p): Path<String>) -> ApiResult<StatusCode> {
    app.engine.disconnect_account(platform(&p)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn overlays(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.overlays().await?)))
}

#[derive(Deserialize)]
pub struct NewOverlay {
    name: String,
    #[serde(default)]
    preset: Option<Preset>,
    /// Canvas size in pixels; both or neither (320×180 to 7680×4320). 1920×1080 when left out.
    #[serde(default)]
    width: Option<i32>,
    #[serde(default)]
    height: Option<i32>,
    /// Copy this overlay's widgets and layers, scaled to `width`×`height` (its own size when
    /// those are left out). `preset` is ignored then.
    #[serde(default)]
    copy_from_id: Option<String>,
}

pub async fn create_overlay(State(app): State<AppState>, Body(b): Body<NewOverlay>) -> ApiResult<impl IntoResponse> {
    let size = match (b.width, b.height) {
        (Some(w), Some(h)) => Some((w, h)),
        (None, None) => None,
        _ => {
            return Err(ferrocast_engine::EngineError::Invalid(
                "width and height go together: send both, or neither for 1920 × 1080.".into(),
            )
            .into());
        }
    };
    let o = app
        .engine
        .create_overlay_with(&b.name, b.preset.unwrap_or(Preset::Starter), size, b.copy_from_id.as_deref())
        .await?;
    Ok((StatusCode::CREATED, Json(json!(o))))
}

pub async fn overlay(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let o = app.engine.overlay(&id).await?;
    Ok(Json(json!(app.engine.overlay_view(&o))))
}

#[derive(Deserialize)]
pub struct OverlayEdit {
    name: String,
    width: i32,
    height: i32,
    widgets: Vec<Widget>,
}

pub async fn update_overlay(
    State(app): State<AppState>,
    api_key: Option<axum::Extension<super::api_keys::ApiKeyPrincipal>>,
    remote: Option<axum::Extension<crate::remote::RemotePrincipal>>,
    Path(id): Path<String>,
    Body(b): Body<OverlayEdit>,
) -> ApiResult<Json<Value>> {
    let current = app.engine.overlay(&id).await?;
    if (api_key.is_some() || remote.is_some()) && crate::remote::widgets_custom_changed(&current.widgets, &b.widgets) {
        return Err(crate::remote::widget_custom_error(
            remote.is_some(),
            "Everything else about an overlay works from here.",
            "Everything else about an overlay works with an API key.",
        ));
    }
    let edited = Overlay { name: b.name, width: b.width, height: b.height, widgets: b.widgets, ..current };
    Ok(Json(json!(app.engine.update_overlay(edited).await?)))
}

pub async fn delete_overlay(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    app.engine.delete_overlay(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn regenerate_url(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.regenerate_overlay_url(&id).await?)))
}

pub async fn add_to_obs(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let added = app.engine.add_to_obs(&id).await.map_err(|e| {
        let api = ApiError::from(e);
        if api.code == "unavailable" {
            api.hint("Or copy the overlay URL and add a Browser Source in OBS yourself.")
        } else {
            api
        }
    })?;
    Ok(Json(json!(added)))
}

pub async fn obs(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(obs_view(&app.engine.obs().await?)))
}

/// OBS as the dashboard shows it: `version` and `scene` at the top level.
pub(crate) fn obs_view(o: &ferrocast_engine::ObsView) -> Value {
    let mut v = json!(o);
    v["version"] = json!(o.status.as_ref().map(|s| s.obs_version.clone()));
    v["scene"] = json!(o.status.as_ref().map(|s| s.scene.clone()));
    v
}

/// What auto-detect finds in OBS's own settings (never the password itself).
pub async fn obs_detect(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.obs_detect().await?)))
}

/// "Use these": back to following OBS's own settings (a typed password is forgotten; the
/// detected one is never copied), then tries OBS.
pub async fn obs_use_detected(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(obs_view(&app.engine.obs_use_detected().await?)))
}

#[derive(Deserialize)]
pub struct ObsBody {
    host: String,
    port: u16,
    /// Absent keeps the saved password; `null` clears it; a string replaces it.
    #[serde(default, deserialize_with = "deserialize_some")]
    password: Option<Option<String>>,
}

fn deserialize_some<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

pub async fn save_obs(State(app): State<AppState>, Body(b): Body<ObsBody>) -> ApiResult<Json<Value>> {
    use ferrocast_engine::PasswordChange;
    let change = match b.password {
        None => PasswordChange::Keep,
        Some(None) => PasswordChange::Clear,
        Some(Some(p)) if p.chars().count() > 256 => {
            return Err(ApiError::invalid("That password is too long."));
        }
        Some(Some(p)) => PasswordChange::Set(p),
    };
    let cfg = ferrocast_obs::ObsConfig { host: b.host, port: b.port };
    Ok(Json(obs_view(&app.engine.save_obs(cfg, change).await?)))
}

pub async fn rules(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.rules()))
}

/// Custom alert HTML and fields are code-like content: PC only, for an API key as for a phone.
fn refuse_custom_code(
    app: &AppState,
    api_key: &Option<axum::Extension<super::api_keys::ApiKeyPrincipal>>,
    remote: &Option<axum::Extension<crate::remote::RemotePrincipal>>,
    stored_id: Option<&str>,
    rule: &AlertRule,
) -> ApiResult<()> {
    if (api_key.is_some() || remote.is_some())
        && crate::remote::rule_custom_changed(&app.engine, stored_id, &json!(rule))
    {
        return Err(crate::remote::alert_custom_error(remote.is_some()));
    }
    Ok(())
}

pub async fn create_rule(
    State(app): State<AppState>,
    api_key: Option<axum::Extension<super::api_keys::ApiKeyPrincipal>>,
    remote: Option<axum::Extension<crate::remote::RemotePrincipal>>,
    Body(mut r): Body<AlertRule>,
) -> ApiResult<impl IntoResponse> {
    refuse_custom_code(&app, &api_key, &remote, None, &r)?;
    if r.id.trim().is_empty() {
        r.id = ferrocast_store::new_id();
    }
    if app.engine.rules().iter().any(|x| x.id == r.id) {
        return Err(ApiError::new(StatusCode::CONFLICT, "conflict", "A rule with that id already exists."));
    }
    Ok((StatusCode::CREATED, Json(json!(app.engine.save_rule(r).await?))))
}

pub async fn update_rule(
    State(app): State<AppState>,
    api_key: Option<axum::Extension<super::api_keys::ApiKeyPrincipal>>,
    remote: Option<axum::Extension<crate::remote::RemotePrincipal>>,
    Path(id): Path<String>,
    Body(mut r): Body<AlertRule>,
) -> ApiResult<Json<Value>> {
    if !app.engine.rules().iter().any(|x| x.id == id) {
        return Err(ApiError::not_found("alert rule"));
    }
    refuse_custom_code(&app, &api_key, &remote, Some(&id), &r)?;
    r.id = id;
    Ok(Json(json!(app.engine.save_rule(r).await?)))
}

pub async fn delete_rule(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    app.engine.delete_rule(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct ClonePlatformRuleBody {
    platform: String,
    #[serde(default)]
    rule: Option<AlertRule>,
}

pub async fn clone_rule_platform(
    State(app): State<AppState>,
    api_key: Option<axum::Extension<super::api_keys::ApiKeyPrincipal>>,
    remote: Option<axum::Extension<crate::remote::RemotePrincipal>>,
    Path(id): Path<String>,
    Body(b): Body<ClonePlatformRuleBody>,
) -> ApiResult<impl IntoResponse> {
    let p = alert_platform(&b.platform)?;
    if let Some(ref r) = b.rule {
        refuse_custom_code(&app, &api_key, &remote, Some(&id), r)?;
    }
    let res = app.engine.clone_rule_for_platform(&id, p, b.rule).await?;
    Ok((StatusCode::CREATED, Json(json!(res))))
}

#[derive(Deserialize)]
pub struct TestBody {
    kind: String,
    #[serde(default)]
    platform: Option<String>,
    /// Show it with this alert design instead of the one in use (the designer's test).
    #[serde(default)]
    design_id: Option<String>,
    /// Major units (₹750 is 750), bits, gifted subs, raid viewers or sub months.
    #[serde(default)]
    amount: Option<f64>,
}

pub async fn test(State(app): State<AppState>, Body(b): Body<TestBody>) -> ApiResult<impl IntoResponse> {
    let p = b.platform.as_deref().map(alert_platform).transpose()?;
    let opts = ferrocast_engine::TestOptions { design_id: b.design_id, amount: b.amount };
    app.engine.test_with(&b.kind, p, opts).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "ok": true }))))
}

pub async fn queue(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.queue().await))
}

pub async fn queue_pause(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.queue_pause().await))
}

pub async fn queue_mute(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.queue_set_muted(true).await))
}

pub async fn queue_unmute(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.queue_set_muted(false).await))
}

pub async fn queue_resume(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.queue_resume().await))
}

pub async fn queue_skip(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.queue_skip().await))
}

pub async fn queue_clear(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.queue_clear().await))
}

pub async fn queue_remove(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.queue_remove(&id).await?)))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    before: Option<i64>,
    limit: Option<u32>,
    kinds: Option<String>,
}

pub async fn events(State(app): State<AppState>, Query(q): Query<EventsQuery>) -> ApiResult<Json<Value>> {
    let kinds: Vec<String> = q
        .kinds
        .map(|k| k.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).take(20).collect())
        .unwrap_or_default();
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let events = app.engine.events(q.before, limit, kinds).await?;
    let next = if events.len() as u32 == limit { events.last().map(|e| e.seq) } else { None };
    Ok(Json(json!({ "events": events, "next_before": next })))
}

pub async fn replay(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    app.engine.replay(&id).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "ok": true }))))
}

pub async fn why(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let w = app.engine.why(&id).ok_or_else(|| {
        ApiError::not_found("event").hint("Ferrocast remembers why for the last 500 events of this session.")
    })?;
    Ok(Json(json!(w)))
}

fn goal_views(goals: &[Goal]) -> Value {
    json!(goals.iter().map(Goal::view).collect::<Vec<_>>())
}

/// Goals in display units: tips goals in major units of their currency (API-REQUESTS R14).
pub async fn goals(State(app): State<AppState>) -> Json<Value> {
    Json(goal_views(&app.engine.goals()))
}

pub async fn create_goal(State(app): State<AppState>, Body(v): Body<GoalView>) -> ApiResult<impl IntoResponse> {
    let mut g = v.into_goal().map_err(ApiError::invalid)?;
    if g.id.trim().is_empty() {
        g.id = ferrocast_store::new_id();
    }
    if app.engine.goals().iter().any(|x| x.id == g.id) {
        return Err(ApiError::new(StatusCode::CONFLICT, "conflict", "A goal with that id already exists."));
    }
    Ok((StatusCode::CREATED, Json(json!(app.engine.save_goal(g).await?.view()))))
}

pub async fn update_goal(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Body(v): Body<GoalView>,
) -> ApiResult<Json<Value>> {
    let Some(current) = app.engine.goals().into_iter().find(|x| x.id == id) else {
        return Err(ApiError::not_found("goal"));
    };
    let mut g = v.into_goal().map_err(ApiError::invalid)?;
    g.id = id;
    // Progress only moves through events and "adjust", never by editing the goal.
    g.current = current.current;
    Ok(Json(json!(app.engine.save_goal(g).await?.view())))
}

pub async fn delete_goal(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    app.engine.delete_goal(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Adjust {
    /// In display units, like the goal itself (₹ for a rupee tips goal).
    delta: f64,
}

pub async fn adjust_goal(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Body(b): Body<Adjust>,
) -> ApiResult<Json<Value>> {
    let Some(goal) = app.engine.goals().into_iter().find(|x| x.id == id) else {
        return Err(ApiError::not_found("goal"));
    };
    let delta = goal.to_units(b.delta).map_err(ApiError::invalid)?;
    if delta.unsigned_abs() > 1_000_000_000_000 {
        return Err(ApiError::invalid("That change is too large."));
    }
    Ok(Json(json!(app.engine.adjust_goal(&id, delta).await?.view())))
}

pub async fn settings(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.settings()))
}

/// Saves the fields that were sent and keeps the rest, so an older dashboard that doesn't
/// know a setting can't reset it.
pub async fn save_settings(
    State(app): State<AppState>,
    api_key: Option<axum::Extension<super::api_keys::ApiKeyPrincipal>>,
    Body(patch): Body<Value>,
) -> ApiResult<Json<Value>> {
    let Some(patch) = patch.as_object() else {
        return Err(ApiError::invalid("Settings must be an object."));
    };
    // Opening this PC to the network (and to keys over it) is the owner's, on the PC itself.
    if api_key.is_some() {
        let now = json!(app.engine.settings());
        for field in ["lan_access", "api_keys_over_lan"] {
            if let Some(want) = patch.get(field)
                && now.get(field) != Some(want)
            {
                return Err(ApiError::forbidden("Local API keys can't change LAN access settings.")
                    .hint("Change Allow other devices in Settings on this PC."));
            }
        }
    }
    // Agreeing to send crash reports without asking is the owner's too, on the PC itself.
    if api_key.is_some() && super::remote_scope::crash_reports_to_always(&app.engine, patch) {
        return Err(ApiError::forbidden("Local API keys can't turn on automatic crash reports.")
            .hint("Change Send crash reports in Settings on this PC."));
    }
    Ok(Json(json!(app.engine.patch_settings(patch).await?)))
}

pub async fn backups(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    let dir = app.engine.store().dir().to_path_buf();
    let list = app.engine.db(move |_| backup::list(&dir)).await?;
    Ok(Json(json!(list)))
}

pub async fn backup_now(State(app): State<AppState>) -> ApiResult<impl IntoResponse> {
    app.engine.db(|s| s.snapshot("manual")).await?;
    let dir = app.engine.store().dir().to_path_buf();
    let list = app.engine.db(move |_| backup::list(&dir)).await?;
    Ok((StatusCode::CREATED, Json(json!(list))))
}

pub async fn restore_backup(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let dir = app.engine.store().dir().to_path_buf();
    app.engine.db(move |_| backup::schedule_restore(&dir, &id)).await?;
    Ok(Json(json!({ "restart_needed": true, "message": "Restart Ferrocast to finish restoring." })))
}

pub async fn save_tips(State(app): State<AppState>, Body(cfg): Body<Value>) -> ApiResult<Json<Value>> {
    if !cfg.is_object() {
        return Err(ApiError::invalid("The tip page settings must be an object.")
            .hint("Send { handle, display_name, message, razorpay?, kofi?, stripe? }."));
    }
    let saved = app.engine.save_tips(&cfg).await?;
    // Keep the relay's cleaned-up copy: normalised names, and secrets only as "has_secret".
    let mut public = match saved.get("config") {
        Some(c) if c.is_object() => c.clone(),
        _ => return Err(ApiError::unavailable("The relay saved the tip page but didn't send it back. Reload Tips.")),
    };
    if let Some(obj) = public.as_object_mut() {
        obj.insert("page_url".into(), saved["page_url"].clone());
        obj.insert("webhooks".into(), saved["webhooks"].clone());
    }
    let stored = public.clone();
    app.engine.db(move |s| repo::settings::set(s, "tips", &stored)).await?;
    Ok(Json(public))
}

/// Takes the tip page down and forgets the local copy.
pub async fn delete_tips(State(app): State<AppState>) -> ApiResult<StatusCode> {
    app.engine.delete_tips().await?;
    app.engine.db(|s| repo::settings::delete(s, "tips")).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn tips(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    let v: Option<Value> = app.engine.db(|s| repo::settings::get(s, "tips")).await?;
    Ok(Json(v.unwrap_or_else(|| {
        json!({ "handle": "", "display_name": "", "message": "", "page_url": null, "webhooks": null,
                "razorpay": null, "kofi": null, "stripe": null })
    })))
}
