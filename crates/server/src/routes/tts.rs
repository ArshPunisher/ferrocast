//! Text-to-speech voices for Settings › Text-to-speech (API.md §4 TTS, §9.4): the computer's
//! own voices plus, with Pro, Ferrocast voices (cloud and optional on-device local neural);
//! which Ferrocast voice reads; local model install/remove; and a short preview through the
//! same path alerts use.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiResult;
use crate::extract::Body;

/// `GET /api/v1/tts/voices`: this computer's voices (`pro: false`), then Ferrocast cloud
/// voices (`pro: true`), plus installed local neural voices (`pro: true, local: true,
/// unlimited: true`) when Pro is active.
pub async fn voices(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.tts_voices().await))
}

/// `GET /api/v1/tts/cloud`.
pub async fn cloud(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.tts_cloud().await))
}

#[derive(Deserialize)]
pub struct CloudBody {
    /// A Ferrocast voice id, or `null` to read with this computer's voice.
    voice: Option<String>,
}

/// `PUT /api/v1/tts/cloud {voice}`.
pub async fn set_cloud(State(app): State<AppState>, Body(b): Body<CloudBody>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.set_tts_cloud(b.voice).await?)))
}

#[derive(Deserialize, Default)]
pub struct PreviewBody {
    #[serde(default)]
    voice: Option<String>,
}

/// `POST /api/v1/tts/preview {voice?}` → `{ media_id, url, voice, cloud, local, notice }`.
pub async fn preview(State(app): State<AppState>, Body(b): Body<PreviewBody>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(app.engine.tts_preview(b.voice).await?)))
}

/// `GET /api/v1/tts/local-model`.
pub async fn local_model(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.tts_local_model_status()))
}

/// `POST /api/v1/tts/local-model/install` (402 if not Pro; 202 when download starts, 200 if ready).
pub async fn install_local_model(State(app): State<AppState>) -> ApiResult<impl IntoResponse> {
    let status = app.engine.install_tts_local_model().await?;
    let code = if status.installed { StatusCode::OK } else { StatusCode::ACCEPTED };
    Ok((code, Json(json!(status))))
}

/// `DELETE /api/v1/tts/local-model`.
pub async fn remove_local_model(State(app): State<AppState>) -> Json<Value> {
    Json(json!(app.engine.remove_tts_local_model().await))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body as AxumBody;
    use axum::http::{Method, Request, StatusCode};
    use ferrocast_engine::{Engine, now};
    use ferrocast_store::repo;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{AppState, Sessions, auth, rate_limit, router};

    async fn test_app() -> (tempfile::TempDir, Engine, String, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_memory_secrets(dir.path()).await.unwrap();
        let sessions = Arc::new(Sessions::new());
        let token = sessions.desktop_token().to_string();
        let state = AppState {
            engine: engine.clone(),
            sessions,
            guard: auth::Guard { port: 47820, lan: false, dev_origins: vec![] },
            api_limiter: rate_limit::ApiKeyRateLimiter::default(),
        };
        let app = router(state);
        (dir, engine, token, app)
    }

    async fn call(app: &axum::Router, token: &str, method: Method, uri: &str) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:47820")
            .header("authorization", format!("Bearer {token}"))
            .body(AxumBody::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn tts_local_model_routes_enforce_pro_auto_detect_and_delete() {
        let (_dir, engine, token, app) = test_app().await;

        let (st, v) = call(&app, &token, Method::GET, "/api/v1/tts/local-model").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["installed"], false);
        assert_eq!(v["state"], "missing");

        // Install without Pro -> 402 pro_required.
        let (st, err) = call(&app, &token, Method::POST, "/api/v1/tts/local-model/install").await;
        assert_eq!(st, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(err["error"]["code"], "pro_required");

        // Grant Pro and place model files on disk -> auto-detected on GET and POST install returns 200 Ready.
        let n = now().0;
        let pro = json!({
            "pro": true, "status": "active", "plan": "monthly", "subscription_id": "sub_1",
            "current_end": n + 30 * 86_400_000, "access_until": n + 33 * 86_400_000,
            "checked_at": n, "features": { "tts": true }, "quotas": {}
        });
        engine.db(move |s| repo::settings::set(s, "pro_status", &pro)).await.unwrap();
        let model_dir = engine.data_dir().join("models").join("tts").join("kokoro-v1-q8");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("kokoro-v1.0.int8.onnx"), b"weights").unwrap();
        std::fs::write(model_dir.join("voices-v1.0.bin"), b"voices").unwrap();
        let runner = if cfg!(windows) { "ferrocast-tts-runner.exe" } else { "ferrocast-tts-runner" };
        std::fs::write(model_dir.join(runner), b"runner").unwrap();

        let (st, v) = call(&app, &token, Method::GET, "/api/v1/tts/local-model").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["installed"], true);
        assert_eq!(v["available"], true);
        assert_eq!(v["state"], "ready");

        let (st, v) = call(&app, &token, Method::POST, "/api/v1/tts/local-model/install").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["installed"], true);

        let (st, cloud) = call(&app, &token, Method::GET, "/api/v1/tts/cloud").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(cloud["local_model"]["installed"], true);
        assert_eq!(cloud["local_model"]["state"], "ready");

        let (st, voices) = call(&app, &token, Method::GET, "/api/v1/tts/voices").await;
        assert_eq!(st, StatusCode::OK);
        let locals: Vec<&Value> = voices.as_array().unwrap().iter().filter(|x| x["local"] == true).collect();
        assert_eq!(locals.len(), 4);
        assert!(locals.iter().all(|x| x["unlimited"] == true && x["pro"] == true));

        let (st, removed) = call(&app, &token, Method::DELETE, "/api/v1/tts/local-model").await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(removed["installed"], false);
        assert_eq!(removed["state"], "missing");
        assert!(!model_dir.exists());

        engine.shutdown();
    }
}
