//! The loopback HTTP + WebSocket server (ARCHITECTURE.md §1, API.md).
//!
//! Serves the dashboard at `/app`, its API at `/api/v1`, overlays at `/o/<token>/`, all on
//! 127.0.0.1 by default. The desktop window and a paired browser use exactly the same API.

// The API's own description (`spec.rs`) is one large `json!` literal, and the Stats reply's part
// of it has grown past the default depth.
#![recursion_limit = "256"]

mod assets;
mod auth;
mod error;
mod extract;
pub(crate) mod rate_limit;
mod remote;
mod routes;
pub mod spec;
mod ws;

use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::serve::{IncomingStream, Listener};
use ferrocast_engine::Engine;
use ferrocast_engine::api_keys::ApiKeyAuth;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub use auth::Sessions;
pub use error::ApiError;

/// Default port; the next free one is used when it's taken.
pub const DEFAULT_PORT: u16 = 47820;
/// Largest JSON body the API accepts.
pub const JSON_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub port: u16,
    /// Listen on every interface (phone on the same Wi-Fi). Off by default (R-43).
    pub lan: bool,
    /// Extra origins allowed to call the API, for frontend development.
    pub dev_origins: Vec<String>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        let dev = std::env::var("FERROCAST_DEV_ORIGIN").ok().into_iter().filter(|s| !s.is_empty()).collect();
        ServeOptions { port: DEFAULT_PORT, lan: false, dev_origins: dev }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AppState {
    pub engine: Engine,
    pub sessions: Arc<Sessions>,
    pub guard: auth::Guard,
    pub api_limiter: rate_limit::ApiKeyRateLimiter,
}

/// A running server.
#[derive(Debug)]
pub struct Server {
    pub addr: SocketAddr,
    pub sessions: Arc<Sessions>,
    pub task: tokio::task::JoinHandle<()>,
}

impl Server {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }
}

/// The OS's "not now" errors from opening a socket: out of network buffers (ENOBUFS, os error 55
/// on a Mac, 105 on Linux, 10055 on Windows), out of memory or file handles, or "try again".
/// They pass by themselves, so binding waits and tries again; an address already in use does
/// not (it moves to the next port).
fn is_transient_bind_error(e: &std::io::Error) -> bool {
    #[cfg(target_os = "macos")]
    const CODES: [i32; 5] = [55, 12, 23, 24, 35];
    #[cfg(target_os = "windows")]
    const CODES: [i32; 3] = [10055, 10024, 8];
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    const CODES: [i32; 5] = [105, 12, 23, 24, 11];
    e.kind() == std::io::ErrorKind::OutOfMemory || e.raw_os_error().is_some_and(|c| CODES.contains(&c))
}

/// What the person sees when the computer stays out of network resources for the whole wait.
fn out_of_network_resources(e: &std::io::Error) -> std::io::Error {
    std::io::Error::new(
        e.kind(),
        format!(
            "Your computer has run out of network resources ({e}). Close apps that use the network \
             (a VPN, a download manager, many browser tabs), wait a minute and open Ferrocast again; \
             if it keeps happening, restart your computer."
        ),
    )
}

/// How one round of opening the listener ended.
enum Round {
    Bound(TcpListener),
    /// The computer is short of a resource for now (see [`is_transient_bind_error`]).
    Transient(std::io::Error),
    Failed(std::io::Error),
}

/// One round: `port`, then the next 20 ports when one is taken, and any free port when all are.
async fn bind_round<B, F>(ip: Ipv4Addr, port: u16, bind: &mut B) -> Round
where
    B: FnMut(SocketAddr) -> F,
    F: std::future::Future<Output = std::io::Result<TcpListener>>,
{
    let mut last_err = None;
    for p in port..port.saturating_add(20) {
        match bind(SocketAddr::from((ip, p))).await {
            Ok(l) => return Round::Bound(l),
            Err(e) if is_transient_bind_error(&e) => return Round::Transient(e),
            Err(e) => last_err = Some(e),
        }
    }
    match bind(SocketAddr::from((ip, 0))).await {
        Ok(l) => Round::Bound(l),
        Err(e) if is_transient_bind_error(&e) => Round::Transient(e),
        Err(e) => Round::Failed(last_err.unwrap_or(e)),
    }
}

/// Opens the listener. A transient resource error waits `pause`, doubling up to 2 s, and tries
/// the whole round again, up to `rounds` times; any other failure ends it at once.
async fn bind_listener<B, F>(
    ip: Ipv4Addr,
    port: u16,
    rounds: u32,
    pause: Duration,
    mut bind: B,
) -> std::io::Result<TcpListener>
where
    B: FnMut(SocketAddr) -> F,
    F: std::future::Future<Output = std::io::Result<TcpListener>>,
{
    let rounds = rounds.max(1);
    let mut wait = pause;
    for round in 1..=rounds {
        match bind_round(ip, port, &mut bind).await {
            Round::Bound(l) => return Ok(l),
            Round::Failed(e) => return Err(e),
            Round::Transient(e) if round == rounds => return Err(out_of_network_resources(&e)),
            Round::Transient(e) => {
                tracing::warn!(error = %e, round, "the local server waits for network resources");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(2));
            }
        }
    }
    unreachable!("the last round returns")
}

/// Maximum number of connections simultaneously lingering after an early close.
const LINGER_MAX_CONCURRENT: usize = 64;
const LINGER_TOTAL_TIMEOUT: Duration = Duration::from_secs(1);
const LINGER_IDLE_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
struct LingerGate {
    permits: Arc<Semaphore>,
    #[cfg(test)]
    started: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    finished: Arc<tokio::sync::Notify>,
}

impl LingerGate {
    fn new() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(LINGER_MAX_CONCURRENT)),
            #[cfg(test)]
            started: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            finished: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[derive(Debug)]
struct LingeringListener {
    inner: TcpListener,
    gate: LingerGate,
}

impl Listener for LingeringListener {
    type Io = LingeringStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, addr) = Listener::accept(&mut self.inner).await;
        (LingeringStream::new(stream, self.gate.clone()), addr)
    }

    #[inline]
    fn local_addr(&self) -> io::Result<Self::Addr> {
        Listener::local_addr(&self.inner)
    }
}

/// Adapts `IntoMakeServiceWithConnectInfo<Router, SocketAddr>` for `LingeringListener` because
/// Rust's orphan rules forbid implementing `Connected<IncomingStream<'_, LingeringListener>>`
/// for `SocketAddr` outside `axum`.
#[derive(Clone, Debug)]
struct ConnectInfoMakeService(IntoMakeServiceWithConnectInfo<Router, SocketAddr>);

impl<'a> tower::Service<IncomingStream<'a, LingeringListener>> for ConnectInfoMakeService {
    type Response = <IntoMakeServiceWithConnectInfo<Router, SocketAddr> as tower::Service<SocketAddr>>::Response;
    type Error = Infallible;
    type Future = <IntoMakeServiceWithConnectInfo<Router, SocketAddr> as tower::Service<SocketAddr>>::Future;

    #[inline]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        tower::Service::<SocketAddr>::poll_ready(&mut self.0, cx)
    }

    #[inline]
    fn call(&mut self, stream: IncomingStream<'a, LingeringListener>) -> Self::Future {
        tower::Service::<SocketAddr>::call(&mut self.0, *stream.remote_addr())
    }
}

#[derive(Debug)]
struct LingeringStream {
    inner: Option<TcpStream>,
    gate: LingerGate,
    read_eof: bool,
    wrote_any: bool,
}

impl LingeringStream {
    fn new(stream: TcpStream, gate: LingerGate) -> Self {
        Self { inner: Some(stream), gate, read_eof: false, wrote_any: false }
    }

    fn poll_write_inner(
        &mut self,
        f: impl FnOnce(Pin<&mut TcpStream>) -> Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        let Some(stream) = self.inner.as_mut() else {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed")));
        };
        let poll = f(Pin::new(stream));
        if let Poll::Ready(Ok(n)) = &poll
            && *n > 0
        {
            self.wrote_any = true;
        }
        poll
    }
}

impl AsyncRead for LingeringStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let Some(stream) = this.inner.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        let had_space = buf.remaining() > 0;
        let before = buf.filled().len();
        let poll = Pin::new(stream).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll
            && had_space
            && buf.filled().len() == before
        {
            this.read_eof = true;
        }
        poll
    }
}

impl AsyncWrite for LingeringStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.get_mut().poll_write_inner(|s| s.poll_write(cx, buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().poll_write_inner(|s| s.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.as_ref().is_some_and(AsyncWrite::is_write_vectored)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(stream) = self.get_mut().inner.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        Pin::new(stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(stream) = self.get_mut().inner.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        Pin::new(stream).poll_shutdown(cx)
    }
}

impl Drop for LingeringStream {
    /// RFC 9112 §9.6 lingering close: closing a socket with unread request bytes triggers a TCP
    /// RST that can wipe out an early response (e.g. 401/403/413/415/429) before the peer reads
    /// it. Send FIN and drain unread input briefly when a permit is free; otherwise close at once.
    fn drop(&mut self) {
        if !self.wrote_any || self.read_eof {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(permit) = self.gate.permits.clone().try_acquire_owned() else {
            return;
        };
        let Some(stream) = self.inner.take() else {
            return;
        };
        #[cfg(test)]
        let gate = self.gate.clone();
        #[cfg(test)]
        gate.started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        handle.spawn(async move {
            linger_close(stream, permit).await;
            #[cfg(test)]
            gate.finished.notify_waiters();
        });
    }
}

async fn linger_close(mut stream: TcpStream, _permit: OwnedSemaphorePermit) {
    let _ = stream.shutdown().await;
    let mut buf = [0u8; 4096];
    let now = tokio::time::Instant::now();
    let total = tokio::time::sleep_until(now + LINGER_TOTAL_TIMEOUT);
    let idle = tokio::time::sleep_until(now + LINGER_IDLE_TIMEOUT);
    tokio::pin!(total);
    tokio::pin!(idle);

    loop {
        tokio::select! {
            biased;
            _ = &mut total => break,
            _ = &mut idle => break,
            res = stream.read(&mut buf) => match res {
                Ok(0) => break,
                Ok(_) => idle.as_mut().reset(tokio::time::Instant::now() + LINGER_IDLE_TIMEOUT),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
}

/// Binds and starts serving. Tries `opts.port`, then the next 20 ports.
pub async fn serve(engine: Engine, opts: ServeOptions) -> std::io::Result<Server> {
    serve_with_gate(engine, opts, LingerGate::new()).await
}

async fn serve_with_gate(engine: Engine, opts: ServeOptions, gate: LingerGate) -> std::io::Result<Server> {
    let ip = if opts.lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
    // About 20 s of patience for a computer short of network buffers (os error 55) before giving up.
    let listener = bind_listener(ip, opts.port, 12, Duration::from_millis(250), TcpListener::bind).await?;
    let addr = listener.local_addr()?;
    let sessions = Arc::new(Sessions::new());
    let state = AppState {
        engine: engine.clone(),
        sessions: sessions.clone(),
        guard: auth::Guard { port: addr.port(), lan: opts.lan, dev_origins: opts.dev_origins },
        api_limiter: rate_limit::ApiKeyRateLimiter::default(),
    };
    engine.set_base_url(&format!("http://127.0.0.1:{}", addr.port()));
    // Seed built-ins from the embedded bundle (`default-alert.json`, or `catalog.json` during
    // transition), overlay any re-verified disk cache without blocking on the network, then
    // refresh from the signed cloud catalog in the background.
    engine.set_builtin_designs(assets::builtin_designs()).await;
    engine.load_cached_catalog_builtins().await;
    engine.spawn_catalog_refresh();
    let app = router(state);
    // The dashboard from anywhere answers phones through this same router (Pro F2).
    engine.set_remote_handler(remote::handler(app.clone(), engine.clone(), addr.port()));
    // The obs-websocket server, when the owner switched it on.
    engine.start_obsws();
    let listener = LingeringListener { inner: listener, gate };
    let make = ConnectInfoMakeService(app.into_make_service_with_connect_info::<SocketAddr>());
    let task = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, make).await {
            tracing::error!(error = %e, "the local server stopped");
        }
    });
    tracing::info!(%addr, "local server listening");
    Ok(Server { addr, sessions, task })
}

pub(crate) fn router(state: AppState) -> Router {
    let api = routes::api()
        .layer(DefaultBodyLimit::max(JSON_LIMIT))
        .merge(routes::uploads())
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "no_route", "There's no such API route.") })
        .layer(middleware::from_fn_with_state(state.clone(), api_guard));
    Router::new()
        .nest("/api/v1", api)
        .merge(ws::routes())
        .merge(assets::routes())
        .layer(middleware::from_fn_with_state(state.clone(), host_guard))
        .with_state(state)
}

pub(crate) fn is_loopback(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// Whether a local API key may be used from `peer`: this PC always; another device only when the
/// owner switched on "API keys over LAN". (No peer address: an in-process call, which is this PC.)
pub(crate) fn key_peer_ok(app: &AppState, peer: Option<std::net::SocketAddr>) -> bool {
    peer.is_none_or(|p| is_loopback(p.ip()) || app.engine.settings().api_keys_over_lan)
}

/// Every request: the Host must be ours (anti DNS-rebinding).
async fn host_guard(State(app): State<AppState>, req: Request, next: Next) -> Response {
    if !app.guard.host_ok(req.headers()) {
        return ApiError::forbidden("This address isn't allowed to reach Ferrocast.")
            .hint("Open it at http://127.0.0.1, or turn on LAN access in Settings.")
            .into_response();
    }
    next.run(req).await
}

/// API requests: Origin check, CORS for dev origins, and the session token. A request from
/// the relay's tunnel carries a `RemotePrincipal` instead (only `remote::Handler` can set it)
/// and is checked against its role.
async fn api_guard(State(app): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(p) = req.extensions().get::<remote::RemotePrincipal>() {
        let path = req.uri().path();
        let rel = path.strip_prefix("/api/v1").unwrap_or(path);
        if !routes::remote_scope::allowed(p.role, req.method().as_str(), rel) {
            return remote::not_allowed(p.role).into_response();
        }
        return next.run(req).await;
    }
    if !app.guard.origin_ok(req.headers()) {
        return ApiError::forbidden("Requests from other websites aren't allowed.").into_response();
    }
    let dev_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|o| o.to_str().ok())
        .filter(|o| app.guard.dev_origins.iter().any(|d| d == o))
        .map(str::to_string);
    if req.method() == Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        add_cors(&mut res, dev_origin.as_deref());
        return res;
    }
    let path = req.uri().path();
    let rel = path.strip_prefix("/api/v1").unwrap_or(path).to_string();
    // GETs may carry the token as ?session= or ?key= so <img>/<audio> and WebSocket clients can auth.
    // An API key in the query is for the live socket only (a URL ends up in logs and history).
    let query_token = (req.method() == Method::GET)
        .then(|| {
            let q = req.uri().query().unwrap_or("");
            query_param(q, "session").or_else(|| if rel == "/live" { query_param(q, "key") } else { None })
        })
        .flatten();
    let token = auth::bearer(req.headers()).map(str::to_string).or(query_token);
    if let Some(tok) = token.as_deref()
        && ferrocast_core::api_keys::has_api_key_prefix(tok)
    {
        // `/api/v1/live` authenticates inside `ws::live` where `WebSocketUpgrade` runs. All other
        // routes, including `/session/pair`, are checked here so an API key can never pair.
        if rel != "/live" {
            return handle_api_key_request(app, req, next, tok, &rel, dev_origin.as_deref()).await;
        }
    } else {
        let open = rel == "/session/pair" || rel == "/live";
        if !open {
            let ok = token.is_some_and(|t| app.sessions.valid(&t));
            if !ok {
                let mut res = ApiError::unauthorized().into_response();
                add_cors(&mut res, dev_origin.as_deref());
                return res;
            }
        }
    }
    let mut res = next.run(req).await;
    add_cors(&mut res, dev_origin.as_deref());
    res
}

async fn handle_api_key_request(
    app: AppState,
    mut req: Request,
    next: Next,
    token: &str,
    rel: &str,
    dev_origin: Option<&str>,
) -> Response {
    // A key is for programs on this PC: not from another device (unless the owner allowed it),
    // and never from a web page (a browser sends an Origin; only the dashboard's dev servers do).
    let peer = req.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0);
    let from_a_page = req
        .headers()
        .get(header::ORIGIN)
        .is_some_and(|o| !o.to_str().is_ok_and(|o| app.guard.dev_origins.iter().any(|d| d == o)));
    if !key_peer_ok(&app, peer) || from_a_page {
        let mut res = ApiError::forbidden(if from_a_page {
            "An API key can't be used from a web page."
        } else {
            "API keys only work from this computer."
        })
        .hint("Turn on API keys over LAN in Settings on this PC to use one from another device.")
        .into_response();
        add_cors(&mut res, dev_origin);
        return res;
    }
    // Failed tries are counted by address: past the allowance a guesser is turned away before
    // the database is touched.
    let ip = peer.map_or_else(|| "local".to_string(), |p| p.ip().to_string());
    if rate_limit::BAD_KEYS.is_over(&ip) {
        let mut res = ApiError::too_many(60).into_response();
        add_cors(&mut res, dev_origin);
        return res;
    }
    let Ok(ApiKeyAuth::Valid(summary)) = app.engine.authenticate_api_key(token).await else {
        let _ = rate_limit::BAD_KEYS.check(&ip);
        let mut res = ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "Invalid, revoked, or expired API key.")
            .into_response();
        add_cors(&mut res, dev_origin);
        return res;
    };

    let method = req.method().as_str().to_string();
    let safe_path = routes::remote_scope::audit_path(rel);
    let (limit, remaining) = match app.api_limiter.check(&summary.id) {
        rate_limit::RateDecision::Allowed { limit, remaining } => (limit, remaining),
        rate_limit::RateDecision::Exceeded { limit, retry_after_secs } => {
            // One row per key per window: a flood of refused requests isn't a flood of writes.
            if rate_limit::audit_429_now(&summary.id) {
                app.engine.record_api_key_usage(&summary.id, &summary.name, &method, &safe_path, 429).await;
            }
            let mut res = ApiError::too_many(retry_after_secs).into_response();
            insert_rate_headers(&mut res, limit, 0);
            add_cors(&mut res, dev_origin);
            return res;
        }
    };

    if !routes::remote_scope::api_key_allowed(&summary.scopes, &method, rel) {
        app.engine.record_api_key_usage(&summary.id, &summary.name, &method, &safe_path, 403).await;
        let mut res = ApiError::forbidden(format!("This API key does not have permission for {method} {safe_path}."))
            .into_response();
        insert_rate_headers(&mut res, limit, remaining);
        add_cors(&mut res, dev_origin);
        return res;
    }

    req.extensions_mut().insert(routes::api_keys::ApiKeyPrincipal {
        id: summary.id.clone(),
        name: summary.name.clone(),
        scopes: summary.scopes.clone(),
    });
    let mut res = next.run(req).await;
    let status = res.status().as_u16();
    app.engine.record_api_key_usage(&summary.id, &summary.name, &method, &safe_path, status).await;
    insert_rate_headers(&mut res, limit, remaining);
    add_cors(&mut res, dev_origin);
    res
}

fn insert_rate_headers(res: &mut Response, limit: usize, remaining: usize) {
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&limit.to_string()) {
        h.insert(HeaderName::from_static("x-ratelimit-limit"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&remaining.to_string()) {
        h.insert(HeaderName::from_static("x-ratelimit-remaining"), v);
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key && !v.is_empty()).then(|| v.to_string())
    })
}

fn add_cors(res: &mut Response, origin: Option<&str>) {
    let Some(origin) = origin.and_then(|o| HeaderValue::from_str(o).ok()) else {
        return;
    };
    let h = res.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("authorization, content-type"));
    h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PUT, DELETE"));
    h.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("content-disposition, retry-after, x-ratelimit-limit, x-ratelimit-remaining"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
}

#[cfg(test)]
mod api_keys_tests;
#[cfg(test)]
mod automations_tests;
#[cfg(test)]
mod bind_tests;
#[cfg(test)]
mod clips_exposure_tests;
#[cfg(test)]
mod designs_tests;
#[cfg(test)]
mod obsws_tests;
#[cfg(test)]
mod plugins_tests;
#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod scope_tests;
#[cfg(test)]
mod spec_tests;
#[cfg(test)]
mod store_tests;
#[cfg(test)]
mod tests;
