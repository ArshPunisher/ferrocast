//! Wires adapters, the bot, moderation and alerts together (ARCHITECTURE.md §1).
//!
//! One task reads every event from a single channel, in order, and runs the pipeline in
//! [`pipeline`]. A second task drives the alert queue. Everything else (the HTTP server,
//! adapters) talks to the engine through [`Engine`]'s methods and channels.
//!
//! Startup is staged (R-30): the store loads, state is built, and only then does the
//! pipeline start reading. Adapters may connect earlier; their events wait in the channel.

mod accounts;
mod actions;
pub mod api_keys;
mod backups;
pub mod clips;
mod cloud_backup;
mod cloud_bot;
mod cloud_sync;
#[cfg(test)]
mod cloud_sync_tests;
mod crash_report;
#[cfg(test)]
mod crash_report_tests;
#[cfg(test)]
mod golive_tests;
pub use cloud_backup::KEY_FILE_NAME as CLOUD_BACKUP_KEY_FILE;
pub mod automation;
mod channel_totals;
mod chat_tts;
mod demo;
#[cfg(test)]
mod demo_tests;
pub mod designs;
pub mod diagnostics;
mod discord;
mod dispatcher;
mod error;
mod ferro_account;
pub mod ffmpeg_get;
pub mod fonts;
mod giveaways;
pub mod golive;
pub mod golive_plan;
mod guests;
mod history;
pub mod import;
mod labels;
pub mod links;
pub use links::LinksView;
mod loyalty;
pub mod music;
mod obs;
pub mod obs_theme;
mod patch;
mod pipeline;
pub mod plugin_catalog;
pub mod plugin_logic;
pub mod plugins;
mod polls;
mod pro;
pub mod producer;
pub mod speech_model;
pub mod tts_model;
pub use pro::{ProStatus, ProView};
pub mod obsws;
mod recap;
pub mod reels;
mod relay;
mod remote;
pub mod safe_mode;
pub mod smart;
pub use remote::{
    IN_FLIGHT as REMOTE_IN_FLIGHT, MAX_RESPONSE as REMOTE_MAX_RESPONSE, RemoteHandler, RemoteRequest, RemoteResponse,
    TunnelView,
};
pub use safe_mode::{SafeModeStatus, StartOptions};
mod snapshot;
pub mod speech;
mod starter;
pub mod store_catalog;
pub mod stream_report;
#[cfg(test)]
mod stream_report_tests;
pub mod studio;
pub mod studio_host;
mod timers;
mod updates;
mod widgets;
pub use updates::{
    AvailableUpdate, CHECK_WAIT, CURRENT_VERSION, DOWNLOAD_URL, InstallPhase, InstallState, UpdateProblem, UpdateView,
    update_channel,
};
pub mod sponsor_counter;
mod sponsor_report;
mod sponsors;
mod tip_pro;
pub use tip_pro::TIP_IMAGES;
mod viewers;
mod weekly_email;
mod welcome;

pub mod frames;
pub mod state;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use ferrocast_connector::{Connector, EventSink, SINK_CAPACITY};
use ferrocast_core::command::Cooldowns;
use ferrocast_core::dedupe::Deduper;
use ferrocast_core::event::{Event, Millis, Platform};
use ferrocast_core::queue::AlertQueue;
use ferrocast_store::{Store, StoreError, repo};
use tokio::sync::{Notify, broadcast, mpsc};

pub use accounts::{BROWSER_NOTICE, ConnectFlow, PlatformApps};
pub use actions::TestOptions;
pub use channel_totals::ChannelTotalsView;
pub use discord::{DiscordFailure, DiscordView};
pub use error::EngineError;
use frames::{LiveFrame, OverlayFrame};
pub use obs::{ObsDetectView, ObsView, PasswordChange};
pub use sponsor_counter::{SponsorConfig, SponsorsStateView};
pub use sponsors::{MAX_SPONSOR_IMAGE_BYTES, SponsorInput, SponsorReportSummary};
pub use starter::StarterResult;
use state::{ConnectorView, EngineSettings, State};

/// Current wall-clock time. Only the engine reads the clock; `core` gets time passed in.
pub fn now() -> Millis {
    Millis(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0),
    )
}

/// Message ids we hid (filtered, deleted, banned): kept out of overlay snapshots.
const HIDDEN_KEEP: usize = 2_000;

/// Hidden message keys as a set for lookups plus their order for trimming.
type Hidden = (HashSet<(Platform, String)>, VecDeque<(Platform, String)>);

/// The engine. Cheap to clone; all clones share one instance.
#[derive(Debug, Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    data_dir: std::path::PathBuf,
    store: Arc<Store>,
    state: RwLock<State>,
    connectors: RwLock<HashMap<Platform, Arc<dyn Connector>>>,
    queue: tokio::sync::Mutex<AlertQueue>,
    queue_changed: Notify,
    /// One settings save at a time, so two quick saves can't land in the wrong order.
    config: tokio::sync::Mutex<()>,
    dedupe: Mutex<Deduper>,
    cooldowns: Mutex<Cooldowns>,
    hidden: Mutex<Hidden>,
    /// The last dashboard `event` frames, so a socket that reconnects can catch up (R11).
    recent_events: Mutex<Recent>,
    seq: AtomicU64,
    sink: EventSink,
    live_tx: broadcast::Sender<LiveFrame>,
    overlay_tx: broadcast::Sender<OverlayFrame>,
    base_url: RwLock<String>,
    secrets: Arc<dyn ferrocast_secrets::Secrets>,
    apps: accounts::PlatformApps,
    adapters: Mutex<HashMap<Platform, tokio::task::JoinHandle<()>>>,
    youtube_wake: Mutex<Option<Arc<Notify>>>,
    viewer_wake: tokio::sync::watch::Sender<u64>,
    viewer_task: Mutex<Option<tokio::task::AbortHandle>>,
    /// The last follower and subscriber totals of each connected channel (Counter widget).
    totals: Mutex<channel_totals::Totals>,
    totals_task: Mutex<Option<tokio::task::AbortHandle>>,
    /// One total write at a time, and none while an account's totals are being removed.
    totals_io: tokio::sync::Mutex<()>,
    live_epoch: [AtomicU64; 3],
    viewer_fresh_gen: [AtomicU64; 3],
    /// The Ferrocast account sign-in in progress (or its last problem).
    account_flow: Mutex<ferro_account::Flow>,
    relay_link: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Who chatted this interval, for watch-time points.
    activity: Mutex<ferrocast_core::loyalty::Activity>,
    points_cooldown: Mutex<loyalty::PointsCooldowns>,
    poll: Mutex<polls::PollSlot>,
    poll_op: tokio::sync::Mutex<()>,
    /// Held while the Paid Menu and its sounds are saved.
    menu_save: tokio::sync::Mutex<()>,
    giveaway: tokio::sync::Mutex<giveaways::GiveawaySlot>,
    highlight: Mutex<widgets::HighlightSlot>,
    /// When the last welcome went out (they're spaced out during raids).
    last_welcome: Mutex<Option<ferrocast_core::event::Millis>>,
    discord_posts: Mutex<discord::LastPosts>,
    /// Pro Discord bot: perk events waiting for the relay, whether the bot posts go-live.
    discord_pro: Mutex<discord::DiscordPro>,
    /// One Discord perk save or upload round at a time.
    discord_pro_io: tokio::sync::Mutex<()>,
    /// One stream-end flush at a time (never behind a perk upload).
    discord_ends_io: tokio::sync::Mutex<()>,
    /// What the update feed offers, as the desktop shell last saw it.
    update: Mutex<updates::UpdateState>,
    /// Finished update checks, for `POST /updates/check` to wait on.
    update_checks: tokio::sync::watch::Sender<u64>,
    install_update: Notify,
    check_update: Notify,
    restart_update: Notify,
    /// The import preview that can be applied, and one import step at a time.
    import: Mutex<import::Slot>,
    overlay_import: import::overlay::OverlayPreviewSlot,
    import_busy: tokio::sync::Mutex<()>,
    streamelements_api: RwLock<String>,
    google_fonts_api: RwLock<String>,
    /// Wakes the OBS connection task when its settings change.
    obs_wake: Notify,
    /// Where OBS's own settings are looked for.
    obs_paths: RwLock<Vec<std::path::PathBuf>>,
    /// The design catalogue shipped inside the embedded bundle (offline fallback seed).
    shipped_builtins: RwLock<Arc<Vec<ferrocast_core::design::Design>>>,
    /// Active built-in designs served by `GET /designs` (cloud catalog core items -> disk cache -> shipped).
    builtins: RwLock<Arc<Vec<ferrocast_core::design::Design>>>,
    /// Items pulled from the signed Store catalog (`pulled` tombstones).
    pulled_items: RwLock<Arc<Vec<store_catalog::PulledItem>>>,
    /// Serializes alert design selection / cloud sync / catalog pin updates.
    alert_design_lock: tokio::sync::Mutex<()>,
    /// Test alerts that asked for a particular design.
    test_designs: Mutex<designs::TestDesigns>,
    /// Studio: counters, quotes, modules, stream info, show, OBS helpers, moments.
    studio: studio::Studio,
    /// Pro stream history: streams being counted and uploads waiting for the relay.
    history: Mutex<history::History>,
    /// One history save or upload round at a time.
    history_io: tokio::sync::Mutex<()>,
    /// The category last set from Ferrocast, for a stream that starts.
    history_category: Mutex<Option<String>>,
    /// Pro cloud backups: one upload or restore at a time, and its progress.
    cloud_backup: cloud_backup::Cloud,
    /// Pro voices: the relay's voice list, usage, the fallback notice and previews.
    cloud_tts: speech::CloudTts,
    /// On-demand local neural TTS model download/install status (Pro).
    tts_model: tts_model::LocalTtsModelRuntime,
    /// Local neural TTS synthesizer concurrency gate and lazy-load state.
    local_neural: speech::LocalNeuralRuntime,
    /// Pro dashboard from anywhere: the tunnel to the relay and the server's handler.
    remote: remote::Remote,
    /// Producer Seat runtime state (run-scoped IDs, P7 conflict tracker, watch & seat state).
    producer: producer::Producer,
    obsws: obsws::Runtime,
    /// Pro 24/7 cloud bot: the pushed config's version and hashes, counters seen.
    cloud_bot: cloud_bot::CloudBot,
    /// Cloud sync and "Use cloud overlays" (docs/CLOUD.md §1.1): the switches and URLs.
    cloud_sync: Mutex<cloud_sync::Mem>,
    /// Pro smart features: settings, the moderation queue and log, reply limits.
    smart: Mutex<smart::Smart>,
    /// Go live everywhere: the local ingest, destinations and forwarders.
    golive: golive::GoLive,
    /// Music for the screens: the beat OBS hears and the song (Settings › Music).
    music: music::Music,
    /// The Studio's engine, run by the desktop app (2.1, Track B).
    studio_host: studio_host::Slot,
    /// Sponsor Desk timer, counter and reporting runtime.
    sponsors: sponsors::Sponsors,
    /// "When X, do Y" rules and when each last ran.
    automations: Mutex<automation::Automations>,
    /// Logic plugins that are on, loaded and ready to be told about events.
    plugin_logic: Mutex<plugins::Running>,
    /// Unclean-exit detection and Safe Mode state.
    safe_mode: Mutex<safe_mode::SafeModeState>,
    /// Local session/monthly/all-time label counts and hype/combo trains.
    labels: Mutex<labels::LabelRuntime>,
    /// Current stream health tracker persisted to the last-5 streams store.
    stream_health: Mutex<diagnostics::ActiveStreamHealth>,
    /// Serializes support diagnostics bundle creation so concurrent requests don't spike I/O/CPU.
    diagnostics_busy: tokio::sync::Mutex<()>,
    /// One crash-report step at a time (build, preview, send, discard) and the once-per-run start.
    crash_report_op: tokio::sync::Mutex<()>,
    crash_report_started: AtomicBool,
    /// Short-lived cache of slow OS/GPU/audio hardware enumeration for repeated diagnostics calls.
    hardware_probe_cache: diagnostics::HardwareProbeCache,
    /// Opt-in stream telemetry session, sampling, persistence, and upload runtime.
    stream_report: stream_report::StreamReportRuntime,
    /// Avoids repeating `/channels` handle discovery when a legacy YouTube account has no `@handle`.
    youtube_handle_checked: AtomicBool,
    /// Last `next_stream_at` timestamp broadcast to overlays, so schedule ticks detect pass-through.
    last_pushed_next_stream_at: Mutex<Option<Option<i64>>>,
    chat_tts: chat_tts::ChatTtsSlot,
    /// Serializes chat TTS policy/pause/mute transitions with admission and approval dispatch.
    tts_op: tokio::sync::Mutex<()>,
    /// Moderated `(platform, user_id)` pairs whose pending TTS cleanup failed and awaits retry.
    blocked_pending_tts_users: Mutex<HashSet<(Platform, String)>>,
}

/// Picks rustls' crypto provider for the whole process, once. The app links two backends
/// (ring and aws-lc-rs, through different crates), and with both present rustls won't
/// choose: every `wss://` connection (Twitch EventSub, the relay link) then panics in its
/// task and the platform sits on "reconnecting" forever.
pub fn install_tls() {
    // Err means a provider is already installed, which is all we need.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

impl Engine {
    /// Opens the store in `data_dir`, loads state, and starts the pipeline and alert tasks.
    /// Must be called inside a tokio runtime.
    pub async fn start(data_dir: &Path) -> Result<Engine, EngineError> {
        Self::start_with_mode(data_dir, false).await
    }

    /// Starts the desktop engine with unclean-exit detection and optional `--safe-mode` lock.
    pub async fn start_with_mode(data_dir: &Path, safe_mode_flag: bool) -> Result<Engine, EngineError> {
        let engine = Self::start_with(
            data_dir,
            Arc::from(ferrocast_secrets::best_available(data_dir)),
            PlatformApps::from_env(),
        )
        .await?;
        engine.init_safe_mode(data_dir, safe_mode_flag);
        engine.mark_unclean_stream_health().await;
        // After a crash: the report for a yes (or sent on its own when the person said always).
        engine.spawn_crash_report_startup();
        engine.spawn_stream_report_startup();
        // OBS's own settings file in its usual place (`start_with` leaves this empty so
        // tests never read the developer's real OBS).
        engine.set_obs_detect_paths(ferrocast_obs::detect::default_paths());
        engine.watch_obs();
        engine.watch_obs_health();
        engine.watch_live();
        engine.start_golive(ferrocast_golive::ingest::DEFAULT_PORT).await;
        engine.share_ffmpeg();
        // Installed plugins' effects that are on (skipped in Safe Mode).
        engine.load_plugins();
        Ok(engine)
    }

    /// Like [`Engine::start`] with a chosen secret store (tests use memory, never the
    /// developer's real secrets).
    pub async fn start_with_secrets(
        data_dir: &Path,
        secrets: Arc<dyn ferrocast_secrets::Secrets>,
    ) -> Result<Engine, EngineError> {
        Self::start_with(data_dir, secrets, PlatformApps::default()).await
    }

    /// Like [`Engine::start_with_secrets`] with an in-memory secret store (for tests outside
    /// `ferrocast-engine` that shouldn't touch the OS keychain or start background watchers).
    pub async fn start_with_memory_secrets(data_dir: &Path) -> Result<Engine, EngineError> {
        Self::start_with_secrets(data_dir, Arc::new(ferrocast_secrets::MemorySecrets::default())).await
    }

    /// Full control over secrets and platform apps (tests point the apps at fakes).
    pub async fn start_with(
        data_dir: &Path,
        secrets: Arc<dyn ferrocast_secrets::Secrets>,
        apps: PlatformApps,
    ) -> Result<Engine, EngineError> {
        install_tls();
        let dir = data_dir.to_path_buf();
        let store = tokio::task::spawn_blocking(move || -> Result<Store, StoreError> {
            if let Some(id) = ferrocast_store::backup::apply_scheduled_restore(&dir)? {
                tracing::warn!(backup = %id, "restored a backup on start");
            }
            Store::open(&dir)
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))??;
        let store = Arc::new(store);
        ferrocore::fonts::set_extra_fonts_dir(data_dir.join("fonts"));

        let loaded = {
            let s = store.clone();
            tokio::task::spawn_blocking(move || load_state(&s))
                .await
                .map_err(|e| EngineError::Internal(e.to_string()))??
        };
        let (state, queue) = loaded;

        let (sink, rx) = mpsc::channel(SINK_CAPACITY);
        let (live_tx, _) = broadcast::channel(1_024);
        let (overlay_tx, _) = broadcast::channel(1_024);
        // Seqs start from the clock, so they keep growing across restarts and a dashboard
        // reconnecting with an old `since` still gets new events.
        let start_seq = u64::try_from(now().0).unwrap_or(0).saturating_mul(1000);
        let engine = Engine {
            inner: Arc::new(Inner {
                data_dir: data_dir.to_path_buf(),
                store,
                state: RwLock::new(state),
                connectors: RwLock::new(HashMap::new()),
                queue: tokio::sync::Mutex::new(queue),
                queue_changed: Notify::new(),
                config: tokio::sync::Mutex::new(()),
                dedupe: Mutex::new(Deduper::default()),
                cooldowns: Mutex::new(Cooldowns::default()),
                hidden: Mutex::new((HashSet::new(), VecDeque::new())),
                // Anything from before this start is gone: an older `since` gets `resync`.
                recent_events: Mutex::new(Recent { frames: VecDeque::new(), evicted_up_to: start_seq }),
                seq: AtomicU64::new(start_seq),
                sink,
                live_tx,
                overlay_tx,
                base_url: RwLock::new("http://127.0.0.1:47820".into()),
                secrets,
                apps,
                adapters: Mutex::new(HashMap::new()),
                youtube_wake: Mutex::new(None),
                viewer_wake: tokio::sync::watch::Sender::new(0),
                viewer_task: Mutex::new(None),
                totals: Mutex::new(Default::default()),
                totals_task: Mutex::new(None),
                totals_io: tokio::sync::Mutex::new(()),
                live_epoch: std::array::from_fn(|_| AtomicU64::new(0)),
                viewer_fresh_gen: std::array::from_fn(|_| AtomicU64::new(0)),
                account_flow: Mutex::new(Default::default()),
                relay_link: Mutex::new(None),
                activity: Mutex::new(Default::default()),
                points_cooldown: Mutex::new(Default::default()),
                poll: Mutex::new(Default::default()),
                poll_op: tokio::sync::Mutex::new(()),
                menu_save: tokio::sync::Mutex::new(()),
                giveaway: tokio::sync::Mutex::new(Default::default()),
                highlight: Mutex::new(Default::default()),
                last_welcome: Mutex::new(None),
                discord_posts: Mutex::new(Default::default()),
                discord_pro: Mutex::new(Default::default()),
                discord_pro_io: tokio::sync::Mutex::new(()),
                discord_ends_io: tokio::sync::Mutex::new(()),
                update: Mutex::new(Default::default()),
                update_checks: tokio::sync::watch::Sender::new(0),
                install_update: Notify::new(),
                check_update: Notify::new(),
                restart_update: Notify::new(),
                import: Mutex::new(None),
                overlay_import: Mutex::new(Vec::new()),
                import_busy: tokio::sync::Mutex::new(()),
                streamelements_api: RwLock::new(import::streamelements::DEFAULT_API.into()),
                google_fonts_api: RwLock::new(fonts::DEFAULT_GOOGLE_FONTS_API.into()),
                obs_wake: Notify::new(),
                // Tests never read (or connect to) the developer's real OBS: `start` sets the real places.
                obs_paths: RwLock::new(Vec::new()),
                shipped_builtins: RwLock::new(Arc::new(Vec::new())),
                builtins: RwLock::new(Arc::new(Vec::new())),
                pulled_items: RwLock::new(Arc::new(Vec::new())),
                alert_design_lock: tokio::sync::Mutex::new(()),
                test_designs: Mutex::new(Default::default()),
                studio: Default::default(),
                history: Mutex::new(Default::default()),
                history_io: tokio::sync::Mutex::new(()),
                history_category: Mutex::new(None),
                cloud_backup: Default::default(),
                cloud_tts: Default::default(),
                tts_model: Default::default(),
                local_neural: Default::default(),
                remote: Default::default(),
                producer: Default::default(),
                obsws: Default::default(),
                cloud_bot: Default::default(),
                cloud_sync: Mutex::new(Default::default()),
                smart: Mutex::new(Default::default()),
                golive: Default::default(),
                music: Default::default(),
                studio_host: Default::default(),
                sponsors: Default::default(),
                automations: Mutex::new(Default::default()),
                plugin_logic: Mutex::new(Default::default()),
                safe_mode: Mutex::new(Default::default()),
                labels: Mutex::new(Default::default()),
                stream_health: Mutex::new(Default::default()),
                diagnostics_busy: tokio::sync::Mutex::new(()),
                crash_report_op: tokio::sync::Mutex::new(()),
                crash_report_started: AtomicBool::new(false),
                hardware_probe_cache: Default::default(),
                stream_report: Default::default(),
                youtube_handle_checked: AtomicBool::new(false),
                last_pushed_next_stream_at: Mutex::new(None),
                chat_tts: Default::default(),
                tts_op: tokio::sync::Mutex::new(()),
                blocked_pending_tts_users: Mutex::new(Default::default()),
            }),
        };
        // Before the pipeline and the accounts: a platform that still says live starts a new report.
        engine.stream_report_load_leftover().await;
        tokio::spawn(prune(engine.clone()));
        tokio::spawn(backups::run(engine.clone()));
        tokio::spawn(pipeline::run(engine.clone(), rx));
        let vh = tokio::spawn(viewers::run(engine.clone()));
        *engine.inner.viewer_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(vh.abort_handle());
        engine.load_channel_totals().await;
        let th = tokio::spawn(channel_totals::run(engine.clone()));
        *engine.inner.totals_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(th.abort_handle());
        tokio::spawn(dispatcher::run(engine.clone()));
        tokio::spawn(chat_tts::run(engine.clone()));
        tokio::spawn(timers::run(engine.clone()));
        tokio::spawn(schedule::run(engine.clone()));
        tokio::spawn(automation::run(engine.clone()));
        tokio::spawn(loyalty::run(engine.clone()));
        tokio::spawn(polls::run(engine.clone()));
        tokio::spawn(giveaways::run(engine.clone()));
        engine.load_studio().await;
        tokio::spawn(studio::run(engine.clone()));
        tokio::spawn(studio::away::run(engine.clone()));
        tokio::spawn(studio::voice_clip::run(engine.clone()));
        tokio::spawn(studio::game_scenes::run(engine.clone()));
        tokio::spawn(studio::stream_info::youtube_when_live(engine.clone()));
        engine.load_music().await;
        tokio::spawn(music::run(engine.clone()));
        engine.load_history().await;
        tokio::spawn(history::run(engine.clone()));
        tokio::spawn(cloud_backup::run(engine.clone()));
        engine.load_discord_pro().await;
        tokio::spawn(discord::run(engine.clone()));
        engine.load_cloud_bot().await;
        tokio::spawn(cloud_bot::run(engine.clone()));
        engine.load_smart().await;
        tokio::spawn(smart::run(engine.clone()));
        engine.hydrate_labels().await;
        tokio::spawn(labels::run(engine.clone()));
        tokio::spawn(ferro_account::run(engine.clone()));
        engine.guests_at_start();
        engine.tips_at_start().await;
        tokio::spawn(cloud_sync::run(engine.clone()));
        engine.refresh_active_design().await;
        engine.resume_accounts().await;
        engine.recover_pending_auto_config_on_startup();
        engine.load_sponsors().await;
        tokio::spawn(sponsors::run(engine.clone()));
        Ok(engine)
    }

    /// Where adapters send events.
    pub fn sink(&self) -> EventSink {
        self.inner.sink.clone()
    }

    /// Data directory configured when starting this engine.
    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    /// Submits an event (used by the API for tests and by in-process sources).
    pub async fn submit(&self, event: Event) -> Result<(), EngineError> {
        self.inner.sink.send(event).await.map_err(|_| EngineError::Unavailable("the engine is shutting down".into()))
    }

    pub fn subscribe_live(&self) -> broadcast::Receiver<LiveFrame> {
        self.inner.live_tx.subscribe()
    }

    pub fn subscribe_overlays(&self) -> broadcast::Receiver<OverlayFrame> {
        self.inner.overlay_tx.subscribe()
    }

    /// The URL the overlays are served from, set by the server once it knows its port.
    pub fn set_base_url(&self, url: &str) {
        *self.inner.base_url.write().unwrap_or_else(|p| p.into_inner()) = url.trim_end_matches('/').to_string();
    }

    pub fn base_url(&self) -> String {
        self.inner.base_url.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Registers a connected platform. Replaces any previous connector for it.
    pub fn register_connector(&self, c: Arc<dyn Connector>) {
        let platform = c.platform();
        self.inner.connectors.write().unwrap_or_else(|p| p.into_inner()).insert(platform, c);
        self.bump_live_epoch(platform);
        self.wake_viewer_poller();
    }

    pub fn unregister_connector(&self, platform: Platform) {
        self.inner.connectors.write().unwrap_or_else(|p| p.into_inner()).remove(&platform);
        self.bump_live_epoch(platform);
        let (view, cleared) = {
            let mut st = self.state_mut();
            st.connectors.insert(platform_key(platform).into(), ConnectorView::off());
            st.live.remove(&platform);
            let cleared = st.viewers.remove(&platform).map(|_| viewers::overlay_clear_payload(&st.viewers, platform));
            (st.connectors.clone(), cleared)
        };
        if let Some(viewers) = cleared {
            self.send_overlay(OverlayFrame::new(
                frames::Audience::All,
                self.next_seq(),
                "state",
                &serde_json::json!({ "viewers": viewers }),
            ));
        }
        // Open dashboards drop the account at once instead of after a reload.
        self.send_live(LiveFrame::new("status", &serde_json::json!({ "connectors": view })));
        self.wake_viewer_poller();
    }

    pub(crate) fn wake_viewer_poller(&self) {
        self.inner.viewer_wake.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(crate) fn bump_live_epoch(&self, platform: Platform) {
        let idx = match platform {
            Platform::Twitch => 0,
            Platform::Youtube => 1,
            Platform::Kick => 2,
            _ => return,
        };
        self.inner.live_epoch[idx].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn live_epochs(&self) -> [u64; 3] {
        [
            self.inner.live_epoch[0].load(Ordering::Relaxed),
            self.inner.live_epoch[1].load(Ordering::Relaxed),
            self.inner.live_epoch[2].load(Ordering::Relaxed),
        ]
    }

    pub(crate) fn bump_viewer_fresh(&self, platform: Platform) {
        let idx = match platform {
            Platform::Twitch => 0,
            Platform::Youtube => 1,
            Platform::Kick => 2,
            _ => return,
        };
        self.inner.viewer_fresh_gen[idx].fetch_add(1, Ordering::Release);
    }

    pub(crate) fn viewer_fresh_gens(&self) -> [u64; 3] {
        [
            self.inner.viewer_fresh_gen[0].load(Ordering::Acquire),
            self.inner.viewer_fresh_gen[1].load(Ordering::Acquire),
            self.inner.viewer_fresh_gen[2].load(Ordering::Acquire),
        ]
    }

    #[cfg(test)]
    pub(crate) fn stop_viewer_poller(&self) {
        if let Some(h) = self.inner.viewer_task.lock().unwrap_or_else(|p| p.into_inner()).take() {
            h.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn stop_channel_totals_poller(&self) {
        if let Some(h) = self.inner.totals_task.lock().unwrap_or_else(|p| p.into_inner()).take() {
            h.abort();
        }
    }

    /// Held while saving any setting (see `Inner::config`).
    pub(crate) async fn config_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.config.lock().await
    }

    pub(crate) fn connector(&self, platform: Platform) -> Option<Arc<dyn Connector>> {
        self.inner.connectors.read().unwrap_or_else(|p| p.into_inner()).get(&platform).cloned()
    }

    pub(crate) fn connectors(&self) -> Vec<Arc<dyn Connector>> {
        self.inner.connectors.read().unwrap_or_else(|p| p.into_inner()).values().cloned().collect()
    }

    /// Runs a store call on the blocking pool.
    pub async fn db<T, F>(&self, f: F) -> Result<T, EngineError>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> Result<T, StoreError> + Send + 'static,
    {
        let store = self.inner.store.clone();
        tokio::task::spawn_blocking(move || f(&store))
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))?
            .map_err(EngineError::from)
    }

    pub fn store(&self) -> Arc<Store> {
        self.inner.store.clone()
    }

    /// Flushes persistent engine state (SQLite WAL) cleanly during application quit, before
    /// deleting clean-exit markers.
    pub fn shutdown(&self) {
        self.cancel_tts_local_model_download();
        self.local_neural().unload_now();
        self.stream_report_shutdown();
        self.restore_pending_auto_config_on_shutdown();
        if let Err(err) = self.inner.store.checkpoint() {
            tracing::warn!(%err, "SQLite WAL checkpoint failed during engine shutdown");
        }
    }

    pub(crate) fn state(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.inner.state.read().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn state_mut(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.inner.state.write().unwrap_or_else(|p| p.into_inner())
    }

    /// A new frame number. Overlays drop frames at or below the last one they saw, so
    /// every frame sent after a snapshot needs its own.
    pub fn next_seq(&self) -> u64 {
        self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The latest sequence number handed out (for overlay `hello`).
    pub fn current_seq(&self) -> u64 {
        self.inner.seq.load(Ordering::Relaxed)
    }

    pub(crate) fn send_live(&self, frame: LiveFrame) {
        let _ = self.inner.live_tx.send(frame);
    }

    /// Sends an `event` (or its `held` mark) and remembers it for sockets that reconnect.
    pub(crate) fn send_live_event(&self, seq: u64, frame: LiveFrame) {
        {
            let mut r = self.inner.recent_events.lock().unwrap_or_else(|p| p.into_inner());
            r.frames.push_back((seq, frame.clone()));
            while r.frames.len() > RECENT_EVENTS {
                if let Some((old, _)) = r.frames.pop_front() {
                    r.evicted_up_to = r.evicted_up_to.max(old);
                }
            }
        }
        self.send_live(frame);
    }

    /// Frames remembered after `since`, oldest first, and whether some after `since` were
    /// already forgotten (the dashboard should refetch).
    pub fn events_since(&self, since: u64) -> (Vec<LiveFrame>, bool) {
        let r = self.inner.recent_events.lock().unwrap_or_else(|p| p.into_inner());
        let gap = r.evicted_up_to > since;
        (r.frames.iter().filter(|(seq, _)| *seq > since).map(|(_, f)| f.clone()).collect(), gap)
    }

    pub(crate) fn send_overlay(&self, frame: OverlayFrame) {
        let _ = self.inner.overlay_tx.send(frame);
    }

    /// Hides a message from overlays now (memory) and for good (the log), so a reload or a
    /// restart never brings moderated chat back on stream.
    pub(crate) fn hide_message(&self, platform: Platform, id: &str) {
        if id.is_empty() {
            return;
        }
        self.remember_hidden(platform, id);
        self.clear_highlight_if_message(platform, id);
        let engine = self.clone();
        let sid = id.to_string();
        tokio::spawn(async move {
            if let Err(err) = engine.db(move |s| repo::events::hide(s, platform, &sid)).await {
                tracing::error!(%err, "couldn't mark a message hidden");
            }
        });
    }

    /// Hides a person's recent chat (banned or messages cleared).
    pub(crate) fn hide_user(&self, platform: Platform, actor_id: &str) {
        self.clear_highlight_if_user_id(platform, actor_id);
        let engine = self.clone();
        let aid = actor_id.to_string();
        let since = now().0 - 24 * 3_600_000;
        tokio::spawn(async move {
            if let Err(err) = engine.db(move |s| repo::events::hide_user_chat(s, platform, &aid, since)).await {
                tracing::error!(%err, "couldn't hide a user's messages");
            }
        });
    }

    pub(crate) fn remember_hidden_pub(&self, platform: Platform, id: &str) {
        if !id.is_empty() {
            self.remember_hidden(platform, id);
        }
    }

    pub(crate) fn forget_hidden(&self, platform: Platform, id: &str) {
        self.inner.hidden.lock().unwrap_or_else(|p| p.into_inner()).0.remove(&(platform, id.to_string()));
    }

    fn remember_hidden(&self, platform: Platform, id: &str) {
        let mut h = self.inner.hidden.lock().unwrap_or_else(|p| p.into_inner());
        let key = (platform, id.to_string());
        if h.0.insert(key.clone()) {
            h.1.push_back(key);
            while h.1.len() > HIDDEN_KEEP {
                if let Some(old) = h.1.pop_front() {
                    h.0.remove(&old);
                }
            }
        }
    }

    pub(crate) fn is_hidden(&self, platform: Platform, id: &str) -> bool {
        self.inner.hidden.lock().unwrap_or_else(|p| p.into_inner()).0.contains(&(platform, id.to_string()))
    }

    /// Engine settings as saved.
    pub fn settings(&self) -> EngineSettings {
        self.state().settings.clone()
    }

    /// Re-reads everything from the store (after an import). Live connections stay up.
    /// Re-reads saved settings (after an import or restore). What's happening right now
    /// stays: connections, live state, panic mode, the TTS pause and "why" answers.
    pub async fn reload(&self) -> Result<(), EngineError> {
        // No config save can land between the read and the swap and be overwritten.
        let _one_at_a_time = self.inner.config.lock().await;
        let (fresh, _) = self.db(load_state).await?;
        {
            let mut st = self.state_mut();
            let connectors = std::mem::take(&mut st.connectors);
            let live = std::mem::take(&mut st.live);
            let viewers = std::mem::take(&mut st.viewers);
            let session = std::mem::take(&mut st.session);
            let why = std::mem::take(&mut st.why);
            let (panic_on, tts_paused) = (st.panic_on, st.tts_paused);
            *st = State { connectors, live, viewers, session, why, panic_on, tts_paused, ..fresh };
        }
        self.refresh_active_design().await;
        // Auto-replies live outside `State`; an import or restore brings new ones.
        self.load_autoreplies().await;
        self.push_overlay_links_locked().await;
        Ok(())
    }

    /// Saves only the settings that were sent, under the config lock so two dashboards
    /// saving different fields at once both win. Errors name the field.
    pub async fn patch_settings(
        &self,
        patch: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<EngineSettings, EngineError> {
        let _one_at_a_time = self.inner.config.lock().await;
        let current = serde_json::to_value(self.settings()).map_err(|e| EngineError::Internal(e.to_string()))?;
        let mut merged = current.clone();
        for (k, v) in patch {
            // The consent to send crash reports changes only by a save that is about nothing
            // else: a stale settings form (another tab, a tablet on the LAN) saves every field
            // it loaded, and must not put back a choice the person has since changed.
            if k == "crash_reports" && patch.len() > 1 {
                continue;
            }
            let Some(slot) = merged.get_mut(k) else { continue }; // unknown keys are ignored
            let mut one = current.clone();
            one[k.as_str()] = v.clone();
            if serde_json::from_value::<EngineSettings>(one).is_err() {
                let want = match &current[k.as_str()] {
                    serde_json::Value::Bool(_) => "true or false",
                    serde_json::Value::Number(_) => "a whole number",
                    _ => "text",
                };
                return Err(EngineError::Invalid(format!("{k}: must be {want}.")));
            }
            *slot = v.clone();
        }
        let s: EngineSettings = serde_json::from_value(merged).map_err(|e| EngineError::Invalid(e.to_string()))?;
        s.validate().map_err(EngineError::Invalid)?;
        let saved = s.clone();
        self.db(move |st| repo::settings::set(st, "engine", &saved)).await?;
        self.state_mut().settings = s.clone();
        Ok(s)
    }

    pub async fn save_settings(&self, s: EngineSettings) -> Result<EngineSettings, EngineError> {
        let _one_at_a_time = self.inner.config.lock().await;
        let saved = s.clone();
        self.db(move |st| repo::settings::set(st, "engine", &saved)).await?;
        self.state_mut().settings = s.clone();
        Ok(s)
    }
}

/// Deletes old chat, stale ephemeral TTS audio, and expired daily transcripts at start and every
/// six hours (alerts, tips, and user-uploaded media are kept).
async fn prune(engine: Engine) {
    loop {
        let days = engine.settings().keep_chat_days.max(1);
        match engine.db(move |s| repo::events::prune_chat(s, days)).await {
            Ok(n) if n > 0 => tracing::info!(removed = n, "pruned old chat"),
            Ok(_) => {}
            Err(err) => tracing::warn!(%err, "couldn't prune old chat"),
        }
        // Clean up orphaned ephemeral TTS files older than 1 hour, preserving any alert still in
        // the queue and any cached voice previews.
        let mut keep_ids = engine.cloud_tts().preview_ids();
        keep_ids.extend(engine.chat_tts_media_ids());
        {
            let q = engine.inner.queue.lock().await;
            if let Some(id) = q.playing().and_then(|p| p.alert.tts_audio.as_ref()) {
                keep_ids.push(id.clone());
            }
            for w in q.waiting() {
                if let Some(id) = w.alert.tts_audio.as_ref() {
                    keep_ids.push(id.clone());
                }
            }
        }
        let cutoff = now().0 - 3_600_000;
        match engine.db(move |s| repo::media::prune_speech(s, cutoff, &keep_ids)).await {
            Ok(n) if n > 0 => tracing::info!(removed = n, "pruned old tts audio"),
            Ok(_) => {}
            Err(err) => tracing::warn!(%err, "couldn't prune old tts audio"),
        }
        let req_cutoff = now().0 - repo::requests::RETENTION_MS;
        match engine.db(move |s| repo::requests::prune(s, req_cutoff)).await {
            Ok(n) if n > 0 => tracing::info!(removed = n, "pruned finished Paid Menu requests"),
            Ok(_) => {}
            Err(err) => tracing::warn!(%err, "couldn't prune finished Paid Menu requests"),
        }
        if let Some(dir) = engine.transcript_dir() {
            let now_ms = now().0;
            if let Ok(n) = tokio::task::spawn_blocking(move || crate::studio::transcript::prune(&dir, now_ms)).await
                && n > 0
            {
                tracing::info!(removed = n, "pruned old transcripts");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
    }
}

/// How many recent `event` frames a reconnecting dashboard can catch up on.
const RECENT_EVENTS: usize = 500;

/// Recent dashboard frames for replay, and the highest seq already dropped.
#[derive(Debug, Default)]
struct Recent {
    frames: VecDeque<(u64, LiveFrame)>,
    evicted_up_to: u64,
}

pub fn platform_key(p: Platform) -> &'static str {
    match p {
        Platform::Twitch => "twitch",
        Platform::Youtube => "youtube",
        Platform::Kick => "kick",
        Platform::Facebook => "facebook",
        Platform::Tips => "tips",
        Platform::Ferrocast => "ferrocast",
    }
}

/// Loads everything the pipeline needs. A setting that fails to parse stops startup with
/// a clear error rather than silently resetting the streamer's configuration (R-34).
fn load_state(store: &Store) -> Result<(State, AlertQueue), StoreError> {
    use repo::settings::get_or_default;
    let mut st = State {
        settings: get_or_default(store, "engine")?,
        rules: repo::rules::list(store)?,
        filter: get_or_default(store, "filter")?,
        tts: get_or_default(store, "tts")?,
        commands: repo::bot::commands(store)?,
        timers: repo::bot::timers(store)?,
        bans: repo::bot::ban_list(store)?,
        panic: get_or_default(store, "panic")?,
        goals: repo::goals::list(store)?,
        loyalty: get_or_default(store, "loyalty")?,
        welcome: get_or_default(store, "welcome")?,
        ..State::default()
    };
    for key in ["twitch", "youtube", "kick", "facebook", "obs", "relay"] {
        st.connectors.insert(key.into(), ConnectorView::off());
    }
    demo::apply_from_env(&mut st);
    let queue = repo::rules::load_queue(store)?.unwrap_or_default();
    Ok((st, queue))
}

#[cfg(test)]
mod facebook_tests;
pub mod schedule;
#[cfg(test)]
mod schedule_tests;
#[cfg(test)]
mod tests;
