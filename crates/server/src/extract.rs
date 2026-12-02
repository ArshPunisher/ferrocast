//! A JSON body extractor whose failures use our error shape instead of axum's plain text.

use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Request};
use serde::de::DeserializeOwned;

use crate::error::ApiError;

#[derive(Debug)]
pub struct Body<T>(pub T);

/// Like [`Body`], but accepts an empty body and falls back to `T::default()`.
#[derive(Debug)]
pub struct OptionalBody<T>(pub T);

/// JSON requests bigger than `crate::JSON_LIMIT` fail immediately with 413.
fn too_large() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        format!("The request is too big; the limit is {} KB.", crate::JSON_LIMIT / 1024),
    )
}

/// Rejects oversized requests from `Body::size_hint()` before polling `Incoming`, because
/// `http_body_util::Limited` only checks frames as they arrive (which hangs when no body bytes
/// are sent and triggers `100 Continue`).
async fn reject_if_oversized(req: Request) -> Result<Request, ApiError> {
    if axum::body::HttpBody::size_hint(req.body()).lower() > u64::try_from(crate::JSON_LIMIT).unwrap_or(u64::MAX) {
        // Drop `Incoming` and yield once so hyper's `poll_read` sees the dropped body channel
        // and disables keep-alive before `poll_write` encodes the 413 response headers.
        drop(req);
        tokio::task::yield_now().await;
        return Err(too_large());
    }
    Ok(req)
}

impl<S, T> FromRequest<S> for OptionalBody<T>
where
    T: DeserializeOwned + Default,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let req = reject_if_oversized(req).await?;
        let bytes = axum::body::Bytes::from_request(req, state).await.map_err(|_| too_large())?;
        if bytes.is_empty() {
            return Ok(OptionalBody(T::default()));
        }
        serde_json::from_slice::<T>(&bytes)
            .map(OptionalBody)
            .map_err(|e| ApiError::invalid(format!("The request isn't valid JSON ({e}).")))
    }
}

impl<S, T> FromRequest<S> for Body<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let req = reject_if_oversized(req).await?;
        match axum::Json::<T>::from_request(req, state).await {
            Ok(axum::Json(v)) => Ok(Body(v)),
            Err(rej) => Err(match rej {
                JsonRejection::MissingJsonContentType(_) => ApiError::new(
                    axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "wrong_content_type",
                    "Send JSON with the header Content-Type: application/json.",
                ),
                JsonRejection::JsonSyntaxError(_) => ApiError::invalid("The request isn't valid JSON."),
                JsonRejection::JsonDataError(e) => {
                    ApiError::invalid(format!("A field is missing or wrong: {}", e.body_text()))
                }
                JsonRejection::BytesRejection(_) => too_large(),
                other => ApiError::invalid(other.body_text()),
            }),
        }
    }
}
