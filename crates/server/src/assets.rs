//! The embedded dashboard and overlay bundles, and media files with byte ranges.

use std::path::PathBuf;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use rust_embed::Embed;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::error::ApiError;

#[derive(Embed)]
#[folder = "$FERROCAST_WEB_DIR/dashboard"]
struct Dashboard;

#[derive(Embed)]
#[folder = "$FERROCAST_WEB_DIR/overlays"]
struct Overlays;

/// The dashboard may load avatars and emotes from platform CDNs; scripts only from itself. Web
/// panels (the Studio's custom browser docks) frame pages the user picked.
const DASHBOARD_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' data: blob: https:; media-src 'self' blob: data:; font-src 'self' data:; \
    connect-src 'self' ws://127.0.0.1:* ws://localhost:*; frame-src 'self' https: http:; frame-ancestors 'none'; \
    base-uri 'none'; form-action 'none'";

/// Overlays: same, but they're embedded in OBS, never framed by websites.
const OVERLAY_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
    img-src 'self' data: https:; media-src 'self' data: blob:; font-src 'self' data: https:; \
    connect-src 'self' ws://127.0.0.1:* ws://localhost:*; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

pub(crate) fn parse_builtins_from_slices(
    default_alert: Option<&[u8]>,
    legacy_catalog: Option<&[u8]>,
) -> Vec<ferrocast_core::design::Design> {
    if let Some(bytes) = default_alert {
        let parsed = parse_default_alert(bytes);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Some(bytes) = legacy_catalog {
        return parse_catalog(bytes);
    }
    Vec::new()
}

/// The design catalogue bundled with the overlays: prefers `designs/default-alert.json`
/// (single default alert design `builtin.sparky-peeks`), falling back to `designs/catalog.json`
/// during the transition. A missing or unreadable file means no built-ins, never a failed start.
pub(crate) fn builtin_designs() -> Vec<ferrocast_core::design::Design> {
    let default_alert = Overlays::get("designs/default-alert.json");
    let legacy_catalog = Overlays::get("designs/catalog.json");
    parse_builtins_from_slices(
        default_alert.as_ref().map(|f| f.data.as_ref()),
        legacy_catalog.as_ref().map(|f| f.data.as_ref()),
    )
}

/// Reads `designs/default-alert.json`: accepts either a single `Design` object or a
/// `{ format: "ferrocast-designs", version: 1, designs: [...] }` envelope.
pub(crate) fn parse_default_alert(bytes: &[u8]) -> Vec<ferrocast_core::design::Design> {
    let keep = |mut d: ferrocast_core::design::Design| {
        d.built_in = true;
        (d.id.starts_with(ferrocast_engine::designs::BUILTIN_PREFIX) && d.validate().is_ok()).then_some(d)
    };
    if let Ok(d) = serde_json::from_slice::<ferrocast_core::design::Design>(bytes) {
        return keep(d).into_iter().collect();
    }
    parse_catalog(bytes).into_iter().filter_map(keep).collect()
}

#[derive(serde::Deserialize)]
struct Catalog {
    format: String,
    version: u32,
    designs: Vec<serde_json::Value>,
}

/// Reads a catalogue; each design that doesn't parse is skipped with a warning.
pub(crate) fn parse_catalog(bytes: &[u8]) -> Vec<ferrocast_core::design::Design> {
    let catalog: Catalog = match serde_json::from_slice(bytes) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "the built-in design catalogue can't be read");
            return Vec::new();
        }
    };
    if catalog.format != "ferrocast-designs" || catalog.version > 1 {
        tracing::warn!(format = %catalog.format, version = catalog.version, "unknown design catalogue");
        return Vec::new();
    }
    catalog
        .designs
        .into_iter()
        .filter_map(|v| match serde_json::from_value(v) {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!(error = %e, "skipped a built-in design that can't be read");
                None
            }
        })
        .collect()
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(|| async { Redirect::temporary("/app/") }))
        .route("/app", get(|| async { Redirect::permanent("/app/") }))
        .route("/app/", get(dashboard_index))
        .route("/app/{*path}", get(dashboard_file))
        .route("/plugin-panel/{id}", get(plugin_panel_page))
        .route("/alert-sandbox", get(alert_sandbox_page))
        .route("/o/{token}", get(overlay_redirect))
        .route("/o/{token}/", get(overlay_index))
        .route("/o/{token}/{*path}", get(overlay_file))
}

fn file_response<E: Embed>(path: &str, csp: &str) -> Option<Response> {
    let file = E::get(path)?;
    let mime = file.metadata.mimetype().to_string();
    let mut res = Response::new(Body::from(file.data.into_owned()));
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&mime) {
        h.insert(header::CONTENT_TYPE, v);
    }
    // Vite fingerprints files under assets/, so they can be cached for good; HTML can't.
    let cache = if path.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if path.ends_with(".html")
        && let Ok(v) = HeaderValue::from_str(csp)
    {
        h.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    Some(res)
}

/// A panel plugin's page: its own inline code only, no network, framed by the dashboard alone,
/// and without an origin even when opened by itself.
const PANEL_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
    img-src data:; font-src data:; form-action 'none'; base-uri 'none'; frame-ancestors 'self'; sandbox allow-scripts";

/// `GET /plugin-panel/{id}`: a panel plugin's page as a page of its own, for the dashboard's
/// sandboxed frame. In the frame's `srcdoc` it was held to the dashboard's policy too (no inline
/// scripts), so no panel's buttons ever worked in the app (10 Nov, Windows). Outside `/api/v1`,
/// so a phone never reaches it; the page is the plugin's own, nothing secret.
async fn plugin_panel_page(State(app): State<AppState>, Path(id): Path<String>) -> Response {
    let html = match app.engine.plugin_panel(&id).await {
        Ok(v) => v.get("html").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(),
        Err(e) => return ApiError::from(e).into_response(),
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, PANEL_CSP)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(format!("<!doctype html><meta charset=\"utf-8\">{html}")))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The frame's policy: only the bootstrap runs (by nonce, never 'unsafe-inline' for scripts),
/// nothing is fetched but pictures from the allowed hosts, and there is no sound.
fn alert_sandbox_csp(nonce: &str) -> String {
    format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; \
        img-src data: blob: https://static-cdn.jtvnw.net https://yt3.ggpht.com https://files.kick.com https://cdn.ferrocast.com https://cdn.discordapp.com; \
        font-src data: https://fonts.gstatic.com; \
        connect-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'; sandbox allow-scripts"
    )
}

/// Custom alerts are HTML and CSS only. This script cleans the markup (no script, handler,
/// navigation or fetch) and writes the viewer's words in as text. Same file as the overlay's
/// srcdoc copy (ferrocast-web `alert-sandbox-bootstrap.js`).
const ALERT_SANDBOX_BOOTSTRAP: &str = include_str!("../assets/alert-sandbox-bootstrap.js");

/// `GET /alert-sandbox`: bootstrap frame for custom HTML/CSS alert rendering under strict
/// CSP without `allow-same-origin` (API.md §4 / R25).
async fn alert_sandbox_page() -> Response {
    let nonce = crate::auth::random_hex(16);
    let script = ALERT_SANDBOX_BOOTSTRAP.replace("</script", "<\\/script");
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><style>html,body{{margin:0;padding:0;width:100%;height:100%;overflow:hidden;background:transparent;display:flex;align-items:center;justify-content:center}}#fc-custom-root{{width:100%;height:100%;display:flex;align-items:center;justify-content:center;position:relative}}</style><style id=\"fc-custom-style\"></style><div id=\"fc-custom-root\" role=\"status\" aria-live=\"polite\"></div><script nonce=\"{nonce}\">{script}</script>"
    );
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, alert_sandbox_csp(&nonce))
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(html))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn dashboard_index() -> Response {
    file_response::<Dashboard>("index.html", DASHBOARD_CSP).unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}

/// Real files are served; any other path without an extension is a client-side route.
async fn dashboard_file(Path(path): Path<String>) -> Response {
    if let Some(r) = file_response::<Dashboard>(&path, DASHBOARD_CSP) {
        return r;
    }
    let looks_like_file = path.rsplit('/').next().is_some_and(|last| last.contains('.'));
    if looks_like_file {
        return StatusCode::NOT_FOUND.into_response();
    }
    dashboard_index().await
}

async fn overlay_redirect(Path(token): Path<String>) -> Redirect {
    Redirect::permanent(&format!("/o/{}/", token.chars().filter(char::is_ascii_hexdigit).collect::<String>()))
}

async fn overlay_index(State(app): State<AppState>, Path(token): Path<String>) -> Response {
    match app.engine.overlay_by_token(&token).await {
        Ok(Some(_)) => file_response::<Overlays>("index.html", OVERLAY_CSP)
            .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response()),
        _ => (StatusCode::NOT_FOUND, "This overlay URL doesn't exist anymore. Copy it again from Ferrocast.")
            .into_response(),
    }
}

async fn overlay_file(
    State(app): State<AppState>,
    Path((token, path)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if !matches!(app.engine.overlay_by_token(&token).await, Ok(Some(_))) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(id) = path.strip_prefix("media/") {
        return media_response(&app, id, &headers).await;
    }
    file_response::<Overlays>(&path, OVERLAY_CSP).unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}

/// `GET /api/v1/media/{id}` for dashboard previews (auth checked by the API guard).
pub async fn dashboard_media(State(app): State<AppState>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    media_response(&app, &id, &headers).await
}

/// Serves a media file with `Range` support so OBS can seek in videos (Tauri's asset
/// protocol couldn't, R-41).
async fn media_response(app: &AppState, id: &str, headers: &HeaderMap) -> Response {
    let mid = id.to_string();
    let found = app.engine.db(move |s| ferrocast_store::repo::media::get(s, &mid)).await;
    let (media, path): (_, PathBuf) = match found {
        Ok(Some(x)) => x,
        Ok(None) => return ApiError::not_found("file").into_response(),
        Err(e) => return ApiError::from(e).into_response(),
    };
    // Media shares the dashboard's origin, so only ever send it as an image, sound or video.
    if !ferrocast_store::repo::media::servable(&media.mime) {
        return ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media",
            "This file isn't an image, sound or video Ferrocast can play.",
        )
        .hint("Upload it again from the media library.")
        .into_response();
    }
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return ApiError::not_found("file").into_response();
    };
    range_response(file, &media.mime, headers).await
}

/// An open file as a response, honouring one `Range` (a video seeks), sent only as media:
/// `nosniff` and a sandboxing CSP, since it shares the dashboard's origin.
pub(crate) async fn range_response(file: tokio::fs::File, mime: &str, headers: &HeaderMap) -> Response {
    range_response_cached(file, mime, headers, "private, max-age=3600").await
}

/// `range_response` with its own `Cache-Control` (a file reached with a session in its address
/// is sent `no-store`).
pub(crate) async fn range_response_cached(
    mut file: tokio::fs::File,
    mime: &str,
    headers: &HeaderMap,
    cache_control: &str,
) -> Response {
    // The size on disk, not the stored one: a wrong Content-Length breaks the response.
    let len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(_) => return ApiError::not_found("file").into_response(),
    };
    let range = headers.get(header::RANGE).and_then(|r| r.to_str().ok()).and_then(|r| parse_range(r, len));
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox")
        .header(header::REFERRER_POLICY, "no-referrer");
    match range {
        Some((start, end)) => {
            if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            }
            let count = end - start + 1;
            builder = builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::CONTENT_LENGTH, count);
            builder
                .body(Body::from_stream(ReaderStream::new(file.take(count))))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        None if headers.contains_key(header::RANGE) => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => builder
            .header(header::CONTENT_LENGTH, len)
            .body(Body::from_stream(ReaderStream::new(file)))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

/// Parses a single `bytes=a-b`, `bytes=a-` or `bytes=-n` range. Multi-range requests and
/// anything malformed or out of bounds return `None`.
pub(crate) fn parse_range(value: &str, len: u64) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || len == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            if n == 0 {
                return None;
            }
            (len.saturating_sub(n), len - 1)
        }
        (s, "") => (s.parse().ok()?, len - 1),
        (s, e) => (s.parse().ok()?, e.parse::<u64>().ok()?.min(len - 1)),
    };
    (start <= end && start < len).then_some((start, end))
}
