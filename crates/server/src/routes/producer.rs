//! Producer Seat HTTP routes under `/api/v1/producer` (docs/plan/PRODUCER-SEAT.md).
//!
//! - Routes marked **P** (`show`, `scene`, `sounds/{id}`, `oops`, `brb`, `replay`, `marker`,
//!   `alerts/{pause|resume|skip|again}`, `cue`, `chat`, `watch`) are open to `Role::Producer` (and
//!   the local PC session), never to `Owner`/`Mod` phones or local API keys (`remote_scope`).
//! - Management routes (`GET/POST/DELETE /producer/seat`, `PUT /producer/private`) are strictly
//!   PC-only and refuse every remote phone role.
//! - Every producer request emits one `tracing::info!` on the PC with the producer's name and
//!   never logs chat text.

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::extract::{Body, OptionalBody};
use crate::remote::{RemotePrincipal, not_allowed};
use crate::routes::remote_scope::Role;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/producer/show", get(show))
        .route("/producer/scene", post(scene))
        .route("/producer/sounds/{id}", put(sound))
        .route("/producer/oops", post(oops))
        .route("/producer/brb", post(brb))
        .route("/producer/replay", post(replay))
        .route("/producer/marker", post(marker))
        .route("/producer/alerts/pause", post(alerts_pause))
        .route("/producer/alerts/resume", post(alerts_resume))
        .route("/producer/alerts/skip", post(alerts_skip))
        .route("/producer/alerts/again", post(alerts_again))
        .route("/producer/cue", post(cue))
        .route("/producer/chat", get(chat))
        .route("/producer/watch", post(watch_start).delete(watch_stop))
        .route("/producer/seat", get(seat).post(seat_create).delete(seat_delete))
        .route("/producer/private", put(private_set))
}

fn require_pc_only(remote: Option<&Extension<RemotePrincipal>>) -> ApiResult<()> {
    if let Some(Extension(p)) = remote {
        return Err(not_allowed(p.role));
    }
    Ok(())
}

fn check_producer_access(
    app: &AppState,
    remote: Option<&Extension<RemotePrincipal>>,
    action: &'static str,
) -> ApiResult<()> {
    if let Some(Extension(p)) = remote {
        if p.role != Role::Producer {
            return Err(not_allowed(p.role));
        }
        if !app.engine.producer_device_allowed(&p.device_id) {
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "This producer seat was ended.")
                .hint("Ask the streamer for a new link if you still need access."));
        }
        let name = app.engine.producer_name_for(Some(&p.device_id));
        tracing::info!(producer = %name, action, "producer request");
    }
    Ok(())
}

async fn show(State(app): State<AppState>, remote: Option<Extension<RemotePrincipal>>) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "show")?;
    let v = app.engine.producer_show().await?;
    Ok(Json(v))
}

#[derive(Debug, Deserialize)]
struct SceneBody {
    id: String,
}

async fn scene(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    Body(b): Body<SceneBody>,
) -> ApiResult<StatusCode> {
    check_producer_access(&app, remote.as_ref(), "scene")?;
    app.engine.producer_set_scene(&b.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct SoundBody {
    #[serde(default)]
    volume: Option<f64>,
    #[serde(default)]
    muted: Option<bool>,
}

async fn sound(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    Path(id): Path<String>,
    Body(b): Body<SoundBody>,
) -> ApiResult<StatusCode> {
    let action = if b.volume.is_some() { "sound_fader" } else { "sound_mute" };
    check_producer_access(&app, remote.as_ref(), action)?;
    app.engine.producer_set_sound(&id, b.volume, b.muted).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn oops(State(app): State<AppState>, remote: Option<Extension<RemotePrincipal>>) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "oops")?;
    Ok(Json(app.engine.producer_oops().await?))
}

#[derive(Debug, Deserialize)]
struct BrbBody {
    on: bool,
}

async fn brb(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    Body(b): Body<BrbBody>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), if b.on { "brb_on" } else { "brb_off" })?;
    Ok(Json(app.engine.producer_brb(b.on).await?))
}

async fn replay(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "replay")?;
    Ok(Json(app.engine.producer_replay().await?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MarkerBody {
    label: Option<String>,
}

async fn marker(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    OptionalBody(b): OptionalBody<MarkerBody>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "marker")?;
    let saved = app.engine.producer_marker(b.label.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(saved)))
}

async fn alerts_pause(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "alerts_pause")?;
    Ok(Json(app.engine.producer_alerts_action("pause").await?))
}

async fn alerts_resume(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "alerts_resume")?;
    Ok(Json(app.engine.producer_alerts_action("resume").await?))
}

async fn alerts_skip(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "alerts_skip")?;
    Ok(Json(app.engine.producer_alerts_action("skip").await?))
}

async fn alerts_again(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "alerts_again")?;
    Ok(Json(app.engine.producer_alerts_action("again").await?))
}

#[derive(Debug, Deserialize)]
struct CueBody {
    cue: String,
}

async fn cue(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    Body(b): Body<CueBody>,
) -> ApiResult<StatusCode> {
    check_producer_access(&app, remote.as_ref(), "cue")?;
    app.engine.producer_cue(&b.cue).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn chat(State(app): State<AppState>, remote: Option<Extension<RemotePrincipal>>) -> ApiResult<impl IntoResponse> {
    // Log action name only; never log chat lines or viewer text.
    check_producer_access(&app, remote.as_ref(), "chat")?;
    Ok(Json(app.engine.producer_chat().await?))
}

#[derive(Debug, Deserialize)]
struct WatchOfferBody {
    offer: String,
}

async fn watch_start(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    Body(b): Body<WatchOfferBody>,
) -> ApiResult<impl IntoResponse> {
    check_producer_access(&app, remote.as_ref(), "watch_start")?;
    let device = remote.as_ref().map(|Extension(p)| p.device_id.as_str());
    Ok(Json(app.engine.producer_watch_start(device, &b.offer).await?))
}

async fn watch_stop(State(app): State<AppState>, remote: Option<Extension<RemotePrincipal>>) -> ApiResult<StatusCode> {
    check_producer_access(&app, remote.as_ref(), "watch_stop")?;
    app.engine.producer_watch_stop().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn seat(State(app): State<AppState>, remote: Option<Extension<RemotePrincipal>>) -> ApiResult<impl IntoResponse> {
    require_pc_only(remote.as_ref())?;
    Ok(Json(app.engine.producer_seat().await?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreateSeatBody {
    name: Option<String>,
    replace: bool,
}

async fn seat_create(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    OptionalBody(b): OptionalBody<CreateSeatBody>,
) -> ApiResult<impl IntoResponse> {
    require_pc_only(remote.as_ref())?;
    let created = app.engine.producer_create_seat(b.name.as_deref(), b.replace).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn seat_delete(State(app): State<AppState>, remote: Option<Extension<RemotePrincipal>>) -> ApiResult<StatusCode> {
    require_pc_only(remote.as_ref())?;
    app.engine.producer_delete_seat().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PrivateBody {
    scenes: Vec<String>,
    sounds: Vec<String>,
}

async fn private_set(
    State(app): State<AppState>,
    remote: Option<Extension<RemotePrincipal>>,
    Body(b): Body<PrivateBody>,
) -> ApiResult<impl IntoResponse> {
    require_pc_only(remote.as_ref())?;
    Ok(Json(app.engine.producer_set_private(b.scenes, b.sounds).await?))
}
