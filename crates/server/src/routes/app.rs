//! App-level routes for the dashboard: looks, this stream's numbers, updates, first run.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ferrocast_store::repo;
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiResult;

/// The overlay looks every build ships (API-REQUESTS R8). Ids match the overlay bundle;
/// an unknown id falls back to `molten`.
pub const THEMES: [(&str, &str, &str); 5] = [
    ("molten", "Molten", "Liquid-metal cards with a cobalt edge. The default."),
    ("daylight", "Daylight", "Clean white cards that read well on busy games."),
    ("arcade", "Arcade", "Chunky pixel type and hard shadows."),
    ("minimal", "Minimal", "Just the words, for streams that want quiet overlays."),
    ("sticker", "Sticker", "Bright cut-out shapes that pop on camera."),
];

pub async fn themes() -> Json<Value> {
    let list: Vec<Value> = THEMES
        .iter()
        .map(|(id, name, description)| json!({ "id": id, "name": name, "description": description, "pro": false }))
        .collect();
    Json(json!(list))
}

/// The last follower and paid-subscriber totals of each connected channel (the Counter widget).
/// Only connected platforms appear; `status` and `reason` say when a number can't be shown.
pub async fn channel_totals(State(app): State<AppState>) -> Json<Value> {
    Json(json!({ "totals": app.engine.channel_totals() }))
}

/// This stream so far (API-REQUESTS R7). `started_at` stays set after the stream ends so the
/// numbers can still be read; `live` says whether it is still going.
pub async fn session_stats(State(app): State<AppState>) -> Json<Value> {
    let (session, viewers) = app.engine.session_view();
    let messages: u32 = session.chat_lines.values().sum();
    Json(json!({
        "live": app.engine.is_live(),
        "started_at": session.started_at,
        "follows": session.follows,
        "subs": session.subs,
        "tips": session.tips,
        "bits": session.bits,
        "messages": messages,
        "peak_viewers": session.peak_viewers,
        "viewers": viewers,
    }))
}

/// Update state (API-REQUESTS R9): what the desktop found in the signed update feed, when
/// it last looked, what went wrong and how an install is going. The dashboard must never
/// offer an update while `blocked_while_live` (R-60).
pub async fn updates(State(app): State<AppState>) -> Json<ferrocast_engine::UpdateView> {
    Json(app.engine.update_view())
}

/// `POST /updates/check`: "Check for updates". Answers with the result once the desktop
/// has it (or, after a while, `checking: true`; the live `update` frame brings the rest).
pub async fn check_updates(State(app): State<AppState>) -> ApiResult<Json<ferrocast_engine::UpdateView>> {
    Ok(Json(app.engine.check_for_updates(ferrocast_engine::CHECK_WAIT).await?))
}

/// `POST /updates/install`: the desktop downloads it, checks its signature and installs it;
/// the restart waits for `POST /updates/restart`.
pub async fn install_update(State(app): State<AppState>) -> ApiResult<(StatusCode, Json<Value>)> {
    let update = app.engine.request_update_install().await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "installing": update.version }))))
}

/// `POST /updates/restart`: "Restart to finish", never while live (R-60).
pub async fn restart_for_update(State(app): State<AppState>) -> ApiResult<(StatusCode, Json<Value>)> {
    let version = app.engine.request_update_restart()?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "restarting": version }))))
}

/// First run is finished: the dashboard stops showing onboarding (API-REQUESTS R10).
pub async fn setup_complete(State(app): State<AppState>) -> ApiResult<StatusCode> {
    app.engine.db(|s| repo::settings::set(s, "setup_done", &true)).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn setup_done(app: &AppState) -> bool {
    let flag: Option<bool> = app.engine.db(|s| repo::settings::get(s, "setup_done")).await.ok().flatten();
    flag.unwrap_or(false) || app.engine.overlays().await.map(|o| !o.is_empty()).unwrap_or(false)
}
