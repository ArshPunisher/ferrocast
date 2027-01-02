//! Reels (API.md "Reels", docs/plan/REELS.md): find the moments of a recording, edit them as
//! vertical videos and export them as clips. PC only, like the clips they are made of. Slow work
//! is a clip job (`GET /clips/jobs/{id}`).

use axum::Json;
use axum::Router;
use axum::extract::multipart::MultipartError;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ferrocast_engine::reels::doc::ReelDoc;
use ferrocast_engine::reels::media::{CutSilenceReq, ExportReq, MAX_IMPORT};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::extract::{Body, OptionalBody};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/reels", get(list).post(create))
        .route("/reels/find", post(find))
        .route("/reels/media", get(media))
        .route("/reels/media/{id}", get(media_file).delete(remove_media))
        .route("/reels/packs", get(packs))
        .route("/reels/packs/{id}", post(install_pack).delete(remove_pack))
        .route("/reels/packs/{id}/file/{*path}", get(pack_file))
        .route("/reels/styles", get(styles).put(save_styles))
        .route("/reels/{id}", get(open).put(save).delete(remove))
        .route("/reels/{id}/decision", post(decide))
        .route("/reels/{id}/thumbnail", get(thumbnail))
        .route("/reels/{id}/hook-frames", post(hook_frames))
        .route("/reels/{id}/thumbnail-export", post(thumbnail_export))
        .route("/reels/{id}/frame", post(frame))
        .route("/reels/{id}/export", post(export))
        .route("/reels/{id}/cut-silence", post(cut_silence))
        .route("/reels/{id}/words", get(words).post(make_words))
        .route("/reels/{id}/proxy", get(proxy).post(make_proxy))
        .route("/reels/{id}/proxy/{media}", get(proxy_file))
        .route("/reels/{id}/peaks/{media}", get(peaks))
        .route("/reels/{id}/smart", post(titles))
        // The store keeps no reel over 4 MiB.
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(axum::middleware::from_fn(super::clips::at_this_pc))
}

/// The user's own files come in here, bigger than any other body.
pub(crate) fn uploads() -> Router<AppState> {
    Router::new()
        .route("/reels/media", post(add_media))
        .layer(DefaultBodyLimit::max(MAX_IMPORT as usize + 64 * 1024))
        .layer(axum::middleware::from_fn(super::clips::at_this_pc))
}

/// A file as it is, with `Range` so a player can seek.
async fn play(file: Result<std::path::PathBuf, ferrocast_engine::EngineError>, headers: &HeaderMap) -> Response {
    let path = match file {
        Ok(p) => p,
        Err(e) => return ApiError::from(e).into_response(),
    };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    let mime = match ext {
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    };
    match ferrocast_engine::clips::open_plain(&path).map(tokio::fs::File::from_std) {
        Ok(f) => crate::assets::range_response_cached(f, mime, headers, "no-store").await,
        Err(_) => {
            ApiError::new(StatusCode::NOT_FOUND, "reel_file_missing", "That file isn't there any more.").into_response()
        }
    }
}

/// `GET /reels` → `{ reels, ffmpeg_ready, speech_ready, essentials_ready }`, the last changed first.
async fn list(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.reels().await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindBody {
    clip: String,
    #[serde(default)]
    max: Option<usize>,
}

/// `POST /reels/find` `{ clip, max? }` → 202 job: a reel for each of the best moments.
async fn find(State(app): State<AppState>, Body(b): Body<FindBody>) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::ACCEPTED, Json(json!(app.engine.find_reels(&b.clip, b.max).await?))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    #[serde(default)]
    clip: Option<String>,
    #[serde(default)]
    doc: Option<ReelDoc>,
}

/// `POST /reels` `{ clip }` or `{ doc }` → 201 the reel.
async fn create(State(app): State<AppState>, Body(b): Body<CreateBody>) -> ApiResult<impl IntoResponse> {
    let reel = match (b.clip, b.doc) {
        (Some(c), None) => app.engine.reel_from_clip(&c).await?,
        (None, Some(d)) => app.engine.create_reel(d).await?,
        _ => return Err(ApiError::invalid("Send either `clip` or `doc`.")),
    };
    Ok((StatusCode::CREATED, Json(json!(reel))))
}

async fn open(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.reel(&id).await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveBody {
    doc: ReelDoc,
    rev: u64,
}

/// `PUT /reels/{id}` `{ doc, rev }` → the reel. 409 `reel_changed` when `rev` is an old one.
async fn save(State(app): State<AppState>, Path(id): Path<String>, Body(b): Body<SaveBody>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.save_reel(&id, b.doc, b.rev).await?)))
}

async fn remove(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    app.engine.delete_reel(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecideBody {
    keep: Option<bool>,
}

async fn decide(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Body(b): Body<DecideBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.decide_reel(&id, b.keep).await?)))
}

async fn thumbnail(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "image": app.engine.reel_thumbnail(&id).await? })))
}

async fn hook_frames(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "frames": app.engine.reel_hook_frames(&id).await? })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThumbExportBody {
    at_ms: u64,
    #[serde(default)]
    name: Option<String>,
}

async fn thumbnail_export(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Body(b): Body<ThumbExportBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.reel_export_thumbnail(&id, b.at_ms, b.name.as_deref()).await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameBody {
    at: u64,
}

async fn frame(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Body(b): Body<FrameBody>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "image": app.engine.reel_frame(&id, b.at).await? })))
}

/// `POST /reels/{id}/export` `{ name?, height?, fps? }` → 202 job; its output is a clip.
async fn export(
    State(app): State<AppState>,
    Path(id): Path<String>,
    OptionalBody(b): OptionalBody<ExportReq>,
) -> ApiResult<impl IntoResponse> {
    let job = app.engine.export_reel(&id, b).await?;
    Ok((StatusCode::ACCEPTED, Json(json!(job))))
}

/// `POST /reels/{id}/cut-silence` `{ doc?, min_pause_ms?, pad_ms? }` → `{ doc, summary }`.
async fn cut_silence(
    State(app): State<AppState>,
    Path(id): Path<String>,
    OptionalBody(b): OptionalBody<CutSilenceReq>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.cut_reel_silence(&id, b).await?)))
}

async fn make_words(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::ACCEPTED, Json(json!(app.engine.make_reel_words(&id).await?))))
}

async fn words(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "words": app.engine.reel_words(&id).await? })))
}

async fn make_proxy(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::ACCEPTED, Json(json!(app.engine.make_reel_proxy(&id).await?))))
}

async fn proxy(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.reel_proxy(&id).await?)))
}

async fn proxy_file(State(app): State<AppState>, Path((id, m)): Path<(String, String)>, h: HeaderMap) -> Response {
    play(app.engine.reel_proxy_file(&id, &m).await, &h).await
}

async fn peaks(State(app): State<AppState>, Path((id, m)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.reel_peaks(&id, &m).await?)))
}

async fn media(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "media": app.engine.reel_media().await? })))
}

async fn media_file(State(app): State<AppState>, Path(id): Path<String>, h: HeaderMap) -> Response {
    play(app.engine.reel_media_file(&id).await, &h).await
}

/// `DELETE /reels/media/{id}` → 204: to the Trash. 409 `file_in_use` while a reel uses it.
async fn remove_media(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    app.engine.remove_reel_media(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn too_large() -> ApiError {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "That file is over 1 GB.").hint("Pick a smaller one.")
}

fn upload_error(e: MultipartError) -> ApiError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        too_large()
    } else {
        ApiError::invalid(format!("The upload didn't arrive whole: {}", e.body_text())).hint("Try again.")
    }
}

/// `POST /reels/media`, multipart `file` → 201 the added file. It goes to the disk as it arrives.
async fn add_media(State(app): State<AppState>, mut form: Multipart) -> ApiResult<impl IntoResponse> {
    let mut field = loop {
        match form.next_field().await {
            Ok(Some(f)) if f.name() == Some("file") => break f,
            Ok(Some(_)) => continue,
            Ok(None) => return Err(ApiError::invalid("Attach the file in a form field named \"file\".")),
            Err(e) => return Err(upload_error(e)),
        }
    };
    let name = field.file_name().unwrap_or_default().to_string();
    let io = |e: std::io::Error| ApiError::from(ferrocast_store::StoreError::Io(e));
    let dir = app.engine.store().dir().join("tmp");
    tokio::fs::create_dir_all(&dir).await.map_err(io)?;
    // Removed however this ends, a dropped connection too.
    let temp = Temp(dir.join(format!("reel-{}.part", ferrocast_store::new_id())));
    let mut out = tokio::fs::File::create_new(&temp.0).await.map_err(io)?;
    let mut size = 0_u64;
    while let Some(chunk) = field.chunk().await.map_err(upload_error)? {
        size += chunk.len() as u64;
        if size > MAX_IMPORT {
            return Err(too_large());
        }
        out.write_all(&chunk).await.map_err(io)?;
    }
    out.flush().await.map_err(io)?;
    drop(out);
    let made = app.engine.add_reel_media(&temp.0, &name).await?;
    Ok((StatusCode::CREATED, Json(json!(made))))
}

struct Temp(std::path::PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn packs(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.reel_packs().await?)))
}

async fn install_pack(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::ACCEPTED, Json(json!(app.engine.install_reel_pack(&id).await?))))
}

async fn remove_pack(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    app.engine.remove_reel_pack(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn pack_file(State(app): State<AppState>, Path((id, path)): Path<(String, String)>, h: HeaderMap) -> Response {
    play(app.engine.pack_file(&format!("{id}/{path}")), &h).await
}

async fn styles(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "styles": app.engine.reel_styles().await? })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StylesBody {
    styles: Vec<ferrocast_engine::reels::library::ReelStyle>,
}

async fn save_styles(State(app): State<AppState>, Body(b): Body<StylesBody>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "styles": app.engine.save_reel_styles(b.styles).await? })))
}

/// `POST /reels/{id}/smart` → `{ titles, hashtags }`. Pro: our server asks the model.
async fn titles(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(app.engine.smart_titles(&id).await?))
}
