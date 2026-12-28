//! The dashboard from anywhere on this PC (Pro F2, API.md §9.5).
//!
//! [`Handler`] answers the requests that come through the relay's tunnel
//! (`ferrocast_engine::RemoteHandler`): each one runs through **this same router** in-process
//! (`tower::ServiceExt::oneshot`), carrying a [`RemotePrincipal`] extension instead of a
//! session token. A request from the network can't set an extension, so only the tunnel can
//! act as a device; `api_guard` (lib.rs) then checks the role against `routes::remote_scope`
//! (the relay checked the same rules first). Only `Content-Type`, `Accept` and (for media)
//! `Range` reach the router, with this server's own `Host`; only a few headers go back. A
//! media range is cut to 4 MB, so a video preview streams in parts under the relay's 8 MB
//! per answer.
//!
//! The desktop's own routes for Settings › Dashboard anywhere are here too:
//! `GET /pro/remote`, `POST /pro/remote/codes`, `DELETE /pro/remote/devices/{id}`. A phone
//! can never reach them (`/pro/**` is closed to every role).

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use ferrocast_engine::{Engine, REMOTE_MAX_RESPONSE, RemoteHandler, RemoteRequest, RemoteResponse};
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::extract::Body as JsonBody;
use crate::routes::remote_scope::{self, Role};

/// Who a tunnelled request is for. Present only on requests from [`Handler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePrincipal {
    pub device_id: String,
    pub role: Role,
}

/// 403 `not_allowed_for_role`, the same answer the relay gives.
pub(crate) fn not_allowed(role: Role) -> ApiError {
    let message = match role {
        Role::Mod => "Mods can't do that from here.",
        Role::Producer => "Producers can't do that.",
        Role::Owner => "That only works on the streaming PC.",
    };
    ApiError::new(StatusCode::FORBIDDEN, "not_allowed_for_role", message)
        .hint("Accounts, secrets, Pro, export and import stay on the PC itself.")
}

/// Runs phone requests through the router.
pub(crate) struct Handler {
    router: Router,
    engine: Engine,
    host: HeaderValue,
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handler").field("host", &self.host).finish_non_exhaustive()
    }
}

impl Handler {
    pub(crate) fn new(router: Router, engine: Engine, port: u16) -> Handler {
        let host = HeaderValue::from_str(&format!("127.0.0.1:{port}")).unwrap_or(HeaderValue::from_static("127.0.0.1"));
        Handler { router, engine, host }
    }

    #[cfg(test)]
    pub(crate) fn engine_for_tests(&self) -> &Engine {
        &self.engine
    }
}

fn error_response(e: ApiError) -> RemoteResponse {
    let body = json!({ "error": { "code": e.code, "message": e.message, "hint": e.hint } }).to_string();
    RemoteResponse {
        status: e.status.as_u16(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: body.into_bytes(),
    }
}

/// Answers kept from the router's response.
const PASSED_BACK: [HeaderName; 6] = [
    header::CONTENT_TYPE,
    header::CONTENT_DISPOSITION,
    header::CONTENT_RANGE,
    header::ACCEPT_RANGES,
    header::RETRY_AFTER,
    HeaderName::from_static("x-quota-reset"),
];

/// The largest media range one phone request gets (well under the relay's 8 MB answers).
pub(crate) const RANGE_CHUNK: u64 = 4 * 1024 * 1024;

/// A `Range` value cut to [`RANGE_CHUNK`] bytes: `bytes=0-` (a video's first ask) becomes
/// `bytes=0-4194303`, and the player asks for the next part itself. Anything else (several
/// ranges, nonsense) is left for the media route to refuse.
pub(crate) fn clamp_range(value: &str) -> String {
    let Some(spec) = value.trim().strip_prefix("bytes=") else { return value.to_string() };
    if spec.contains(',') {
        return value.to_string();
    }
    let Some((a, b)) = spec.split_once('-') else { return value.to_string() };
    let last = |start: u64| start.saturating_add(RANGE_CHUNK - 1);
    match (a.trim().parse::<u64>().ok(), b.trim()) {
        (Some(start), "") => format!("bytes={start}-{}", last(start)),
        (Some(start), end) => match end.parse::<u64>() {
            Ok(end) if end >= start && end - start >= RANGE_CHUNK => format!("bytes={start}-{}", last(start)),
            _ => value.to_string(),
        },
        (None, n) if a.trim().is_empty() => match n.parse::<u64>() {
            Ok(n) if n > RANGE_CHUNK => format!("bytes=-{RANGE_CHUNK}"),
            _ => value.to_string(),
        },
        _ => value.to_string(),
    }
}

#[async_trait::async_trait]
impl RemoteHandler for Handler {
    async fn handle(&self, r: RemoteRequest) -> RemoteResponse {
        let Some(role) = Role::parse(&r.role) else {
            return error_response(ApiError::new(
                StatusCode::FORBIDDEN,
                "not_allowed_for_role",
                "Unknown device role.",
            ));
        };
        let Ok(method) = Method::from_bytes(r.method.as_bytes()) else {
            return error_response(not_allowed(role));
        };
        let (path, _query) = r.path.split_once('?').unwrap_or((r.path.as_str(), ""));
        let Some(rel) = path.strip_prefix("/api/v1") else {
            return error_response(ApiError::new(StatusCode::NOT_FOUND, "no_route", "There's no such API route."));
        };
        // Checked here and again in `api_guard` (the router's own gate).
        if !remote_scope::allowed(role, method.as_str(), rel) {
            return error_response(not_allowed(role));
        }
        if role == Role::Producer && !self.engine.producer_device_allowed(&r.device_id) {
            return error_response(
                ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "This producer seat was ended.")
                    .hint("Ask the streamer for a new link if you still need access."),
            );
        }
        // Owners may change settings from a phone, but not open this PC to the network.
        if method == Method::PUT && rel == "/settings" && lan_change(&self.engine, &r.body) {
            return error_response(
                ApiError::new(
                    StatusCode::FORBIDDEN,
                    "not_allowed_for_role",
                    "LAN access can only change on the PC itself.",
                )
                .hint("Everything else in Settings works from here."),
            );
        }
        // Nor may it agree to send crash reports without asking.
        if method == Method::PUT && rel == "/settings" && crash_reports_change(&self.engine, &r.body) {
            return error_response(
                ApiError::new(
                    StatusCode::FORBIDDEN,
                    "not_allowed_for_role",
                    "Automatic crash reports can only be turned on on the PC itself.",
                )
                .hint("Everything else in Settings works from here."),
            );
        }
        // Custom alert HTML and fields are code-like content: PC only, like plugins.
        if matches!(method, Method::PUT | Method::POST)
            && rel.starts_with("/alert-rules")
            && custom_code_change(&self.engine, rel, &r.body)
        {
            return error_response(alert_custom_error(true));
        }
        // Widget custom code (config.custom) is PC-only too, across overlays and designs.
        if method == Method::PUT
            && let Some(id) = overlay_id_target(rel)
            && overlay_custom_code_change(&self.engine, id, &r.body).await
        {
            return error_response(not_allowed_widget_custom("Everything else about an overlay works from here."));
        }
        if let Some(id) = design_custom_target(&method, rel)
            && design_custom_code_change(&self.engine, id, &r.body).await
        {
            return error_response(not_allowed_widget_custom("Everything else about a design works from here."));
        }
        let mut builder =
            Request::builder().method(method.clone()).uri(r.path.as_str()).header(header::HOST, self.host.clone());
        let media = method == Method::GET && rel.starts_with("/media/");
        for (k, v) in &r.headers {
            let k = k.to_ascii_lowercase();
            let v = if k == "range" && media { clamp_range(v) } else { v.clone() };
            if (k == "content-type" || k == "accept" || (k == "range" && media))
                && let Ok(v) = HeaderValue::from_str(&v)
            {
                builder = builder.header(k.as_str(), v);
            }
        }
        let Ok(mut req) = builder.body(Body::from(r.body)) else {
            return error_response(ApiError::invalid("That request couldn't be read."));
        };
        req.extensions_mut().insert(RemotePrincipal { device_id: r.device_id, role });
        let res = match self.router.clone().oneshot(req).await {
            Ok(res) => res,
            Err(never) => match never {},
        };
        let status = res.status().as_u16();
        let headers: Vec<(String, String)> = PASSED_BACK
            .iter()
            .filter_map(|n| Some((n.as_str().to_string(), res.headers().get(n)?.to_str().ok()?.to_string())))
            .collect();
        match axum::body::to_bytes(res.into_body(), REMOTE_MAX_RESPONSE).await {
            Ok(body) => RemoteResponse { status, headers, body: body.to_vec() },
            Err(_) => error_response(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "That's too big to open through Ferrocast's servers (8 MB at most).",
            )),
        }
    }

    fn live_allowed(&self, role: &str, frame: &str) -> bool {
        Role::parse(role).is_some_and(|r| remote_scope::live_frame_allowed(r, frame))
    }
}

/// Whether a settings body would switch LAN access (sent and different from now).
/// The custom-code parts of each look (`custom_enabled`, `html`, `fields`), by look id.
fn custom_parts(rule: &Value) -> std::collections::BTreeMap<String, Value> {
    rule.get("variations")
        .and_then(Value::as_array)
        .map(|vs| {
            vs.iter()
                .map(|v| {
                    let id = v.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                    let part = json!([
                        v.get("custom_enabled").and_then(Value::as_bool).unwrap_or(false),
                        v.get("html").and_then(Value::as_str).unwrap_or_default(),
                        v.get("fields").cloned().unwrap_or(json!([])),
                    ]);
                    (id, part)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a save of an alert rule adds or changes custom HTML or fields against what is
/// stored (a rule round-tripped unchanged, or a new look with none, is fine).
fn custom_code_change(engine: &Engine, rel: &str, body: &[u8]) -> bool {
    let Ok(new) = serde_json::from_slice::<Value>(body) else { return false };
    if let Some(id) = rel.strip_prefix("/alert-rules/").and_then(|s| s.strip_suffix("/clone-platform")) {
        return new.get("rule").is_some_and(|rule| rule_custom_changed(engine, Some(id), rule));
    }
    rule_custom_changed(engine, rel.strip_prefix("/alert-rules/"), &new)
}

/// Whether `new` (a rule being saved, `id` the stored one it replaces) adds or changes custom
/// HTML or fields: the same rule for a paired phone and for an API key.
pub(crate) fn rule_custom_changed(engine: &Engine, id: Option<&str>, new: &Value) -> bool {
    let stored = id
        .and_then(|id| engine.rules().into_iter().find(|r| r.id == id))
        .map(|r| custom_parts(&json!(r)))
        .unwrap_or_default();
    let none = json!([false, "", []]);
    custom_parts(new).into_iter().any(|(id, part)| part != *stored.get(&id).unwrap_or(&none))
}

pub(crate) const ALERT_CUSTOM_PC_ONLY: &str = "Custom alert code can only be added or changed on the PC itself.";

pub(crate) fn alert_custom_error(is_remote: bool) -> ApiError {
    if is_remote {
        ApiError::new(StatusCode::FORBIDDEN, "not_allowed_for_role", ALERT_CUSTOM_PC_ONLY)
            .hint("Everything else about an alert works from here.")
    } else {
        ApiError::forbidden(ALERT_CUSTOM_PC_ONLY).hint("Everything else about an alert works with an API key.")
    }
}

pub(crate) const WIDGET_CUSTOM_PC_ONLY: &str = "Custom widget code can only be added or changed on the PC itself.";

pub(crate) fn not_allowed_widget_custom(hint: &str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "not_allowed_for_role", WIDGET_CUSTOM_PC_ONLY).hint(hint)
}

pub(crate) fn forbidden_widget_custom(hint: &str) -> ApiError {
    ApiError::forbidden(WIDGET_CUSTOM_PC_ONLY).hint(hint)
}

pub(crate) fn widget_custom_error(is_remote: bool, remote_hint: &str, key_hint: &str) -> ApiError {
    if is_remote { not_allowed_widget_custom(remote_hint) } else { forbidden_widget_custom(key_hint) }
}

fn overlay_id_target(rel: &str) -> Option<&str> {
    rel.strip_prefix("/overlays/").filter(|id| !id.is_empty() && !id.contains('/'))
}

fn design_custom_target<'a>(method: &Method, rel: &'a str) -> Option<Option<&'a str>> {
    if *method == Method::POST && rel == "/designs" {
        Some(None)
    } else if *method == Method::PUT {
        rel.strip_prefix("/designs/")
            .filter(|id| !id.is_empty() && !id.contains('/') && *id != "active-alert")
            .map(Some)
    } else {
        None
    }
}

fn custom_in_config(config: &Value) -> Option<&Value> {
    config.get("custom").filter(|v| !v.is_null())
}

fn widget_kind_str(kind: ferrocast_core::overlay::WidgetKind) -> &'static str {
    use ferrocast_core::overlay::WidgetKind as K;
    match kind {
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

fn widgets_entries_custom_changed<'a>(
    stored: &[ferrocast_core::overlay::Widget],
    new: impl Iterator<Item = (&'a str, Option<&'a str>, Option<&'a Value>)>,
) -> bool {
    let stored: std::collections::HashMap<&str, (&str, Option<&Value>)> =
        stored.iter().map(|w| (w.id.as_str(), (widget_kind_str(w.kind), custom_in_config(&w.config)))).collect();
    new.into_iter().any(|(id, kind, custom)| {
        let Some(&(old_kind, old_custom)) = stored.get(id) else {
            return custom.is_some();
        };
        custom != old_custom || (custom.is_some() && kind != Some(old_kind))
    })
}

fn widget_json_custom_changed(stored: &[ferrocast_core::overlay::Widget], new_widgets: &[Value]) -> bool {
    widgets_entries_custom_changed(
        stored,
        new_widgets.iter().map(|w| {
            let id = w.get("id").and_then(Value::as_str).unwrap_or_default();
            let kind = w.get("kind").and_then(Value::as_str);
            let custom = w.get("config").and_then(custom_in_config);
            (id, kind, custom)
        }),
    )
}

/// Whether `new` widgets add, change, or strip `config.custom` compared to `stored`.
pub(crate) fn widgets_custom_changed(
    stored: &[ferrocast_core::overlay::Widget],
    new: &[ferrocast_core::overlay::Widget],
) -> bool {
    widgets_entries_custom_changed(
        stored,
        new.iter().map(|w| (w.id.as_str(), Some(widget_kind_str(w.kind)), custom_in_config(&w.config))),
    )
}

fn stored_widget_design(stored: Option<&ferrocast_core::design::Design>) -> (Option<&'static str>, Option<&Value>) {
    match stored.map(|d| &d.content) {
        Some(ferrocast_core::design::DesignContent::Widget(ow)) => {
            (Some(widget_kind_str(ow.widget)), custom_in_config(&ow.config))
        }
        _ => (None, None),
    }
}

fn stored_scene_layers(stored: Option<&ferrocast_core::design::Design>) -> &[ferrocast_core::overlay::Widget] {
    match stored.map(|d| &d.content) {
        Some(ferrocast_core::design::DesignContent::Scene(os)) => os.layers.as_slice(),
        _ => &[],
    }
}

fn stored_theme_scenes(
    stored: Option<&ferrocast_core::design::Design>,
) -> std::collections::HashMap<&str, &[ferrocast_core::overlay::Widget]> {
    match stored.map(|d| &d.content) {
        Some(ferrocast_core::design::DesignContent::Theme(ot)) => {
            ot.scenes.iter().map(|s| (s.key.as_str(), s.layers.as_slice())).collect()
        }
        _ => std::collections::HashMap::new(),
    }
}

/// Whether `new` design adds, changes, or strips `config.custom` on any widget/layer compared to `stored`.
pub(crate) fn design_custom_changed(
    stored: Option<&ferrocast_core::design::Design>,
    new: &ferrocast_core::design::Design,
) -> bool {
    use ferrocast_core::design::DesignContent;
    match &new.content {
        DesignContent::Alert(_) => false,
        DesignContent::Widget(nw) => {
            let (old_kind, old_custom) = stored_widget_design(stored);
            let new_custom = custom_in_config(&nw.config);
            new_custom != old_custom || (new_custom.is_some() && Some(widget_kind_str(nw.widget)) != old_kind)
        }
        DesignContent::Scene(ns) => widgets_custom_changed(stored_scene_layers(stored), &ns.layers),
        DesignContent::Theme(nt) => {
            let old_scenes = stored_theme_scenes(stored);
            nt.scenes.iter().any(|ns| {
                let old_layers = old_scenes.get(ns.key.as_str()).copied().unwrap_or(&[]);
                widgets_custom_changed(old_layers, &ns.layers)
            })
        }
    }
}

fn design_json_custom_changed(stored: Option<&ferrocast_core::design::Design>, new: &Value) -> bool {
    let Some(kind) = new.get("kind").and_then(Value::as_str) else { return false };
    let Some(content) = new.get("content") else { return false };
    match kind {
        "widget" => {
            let (old_kind, old_custom) = stored_widget_design(stored);
            let new_kind = content.get("widget").and_then(Value::as_str);
            let new_custom = content.get("config").and_then(custom_in_config);
            new_custom != old_custom || (new_custom.is_some() && new_kind != old_kind)
        }
        "scene" => {
            let Some(layers) = content.get("layers").and_then(Value::as_array) else { return false };
            widget_json_custom_changed(stored_scene_layers(stored), layers)
        }
        "theme" => {
            let Some(scenes) = content.get("scenes").and_then(Value::as_array) else { return false };
            let old_scenes = stored_theme_scenes(stored);
            scenes.iter().any(|s| {
                let key = s.get("key").and_then(Value::as_str).unwrap_or_default();
                let Some(layers) = s.get("layers").and_then(Value::as_array) else { return false };
                let old_layers = old_scenes.get(key).copied().unwrap_or(&[]);
                widget_json_custom_changed(old_layers, layers)
            })
        }
        _ => false,
    }
}

async fn overlay_custom_code_change(engine: &Engine, id: &str, body: &[u8]) -> bool {
    let Ok(new) = serde_json::from_slice::<Value>(body) else { return false };
    let Some(widgets) = new.get("widgets").and_then(Value::as_array) else { return false };
    let stored = engine.overlay(id).await.ok();
    let stored_widgets = stored.as_ref().map(|o| o.widgets.as_slice()).unwrap_or(&[]);
    widget_json_custom_changed(stored_widgets, widgets)
}

async fn design_custom_code_change(engine: &Engine, id: Option<&str>, body: &[u8]) -> bool {
    let Ok(new) = serde_json::from_slice::<Value>(body) else { return false };
    let stored = match id {
        Some(id) => engine.design(id).await.ok(),
        None => None,
    };
    design_json_custom_changed(stored.as_ref(), &new)
}

fn lan_change(engine: &Engine, body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else { return false };
    let now = json!(engine.settings());
    ["lan_access", "api_keys_over_lan"].iter().any(|f| v.get(f).is_some_and(|want| now.get(f) != Some(want)))
}

fn crash_reports_change(engine: &Engine, body: &[u8]) -> bool {
    let Ok(Value::Object(patch)) = serde_json::from_slice::<Value>(body) else { return false };
    remote_scope::crash_reports_to_always(engine, &patch)
}

/// The handler for `Engine::set_remote_handler`.
pub(crate) fn handler(router: Router, engine: Engine, port: u16) -> Arc<dyn RemoteHandler> {
    Arc::new(Handler::new(router, engine, port))
}

// ── Settings › Dashboard anywhere ────────────────────────────────────────────────────

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/pro/remote", get(view))
        .route("/pro/remote/codes", post(code))
        .route("/pro/remote/devices/{id}", delete(revoke))
}

/// `GET /pro/remote` → `{devices, audit, limits, pc_online, tunnel, available}`.
async fn view(State(app): State<AppState>) -> ApiResult<impl IntoResponse> {
    let v = app.engine.remote_view().await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(v)))
}

#[derive(Debug, Deserialize)]
struct CodeIn {
    role: String,
    #[serde(default)]
    name: Option<String>,
}

/// `POST /pro/remote/codes {role, name?}` → 201 `{code, url, expires_at, role, name}`.
async fn code(State(app): State<AppState>, JsonBody(b): JsonBody<CodeIn>) -> ApiResult<impl IntoResponse> {
    let v = app.engine.remote_code(&b.role, b.name.as_deref()).await?;
    Ok((StatusCode::CREATED, [(header::CACHE_CONTROL, "no-store")], axum::Json(v)))
}

/// `DELETE /pro/remote/devices/{id}` → 204.
async fn revoke(State(app): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    app.engine.remote_revoke(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}
