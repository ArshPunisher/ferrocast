//! Opt-in stream reports endpoints (PC's own window only: `/api/v1/stream-reports*`).

use std::net::SocketAddr;

use axum::Json;
use axum::extract::{ConnectInfo, Extension, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiResult;
use crate::extract::Body;
use crate::remote::RemotePrincipal;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChoiceRequest {
    pub choice: String,
    #[serde(default)]
    pub report_id: Option<String>,
}

/// `GET /api/v1/stream-reports` -> `{ choice, ask, report, forgetting }` (PC only).
pub async fn get(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
) -> ApiResult<Json<Value>> {
    super::diagnostics::ensure_local_loopback(connect, remote)?;
    let state = app.engine.stream_reports_state().await;
    Ok(Json(json!(state)))
}

/// `POST /api/v1/stream-reports/asked` -> 204 (PC only).
pub async fn asked(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
) -> ApiResult<StatusCode> {
    super::diagnostics::ensure_local_loopback(connect, remote)?;
    app.engine.stream_reports_asked().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/v1/stream-reports/choice` `{ choice, report_id? }` -> `{ choice, ask, report, forgetting }` (PC only).
pub async fn set_choice(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Body(b): Body<ChoiceRequest>,
) -> ApiResult<Json<Value>> {
    super::diagnostics::ensure_local_loopback(connect, remote)?;
    let state = app.engine.stream_reports_set_choice(&b.choice, b.report_id.as_deref()).await?;
    Ok(Json(json!(state)))
}
