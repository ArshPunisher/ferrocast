//! Sponsor Desk runtime, CRUD, image validation/serving, Studio control and S7 checkpointing.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use ferrocast_store::StoreError;
use ferrocast_store::repo::sponsors::{self as repo, SponsorNew, SponsorUpdate};
use ferrocore::sponsor as card;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::frames::{LiveFrame, Notice, NoticeLevel};
use crate::sponsor_counter::{
    Blockers, LayerVisibility, PRE_LIVE_REMINDER, SessionSnapshot, ShowRefused, SponsorConfig, SponsorLabel,
    SponsorLang, SponsorPlace, SponsorPosition, SponsorSize, SponsorTracker, SponsorsStateView, TickActions, TickInput,
    validate_every_min, validate_name, validate_show_s,
};
use crate::sponsor_report::{build_html_report, report_filename};
use crate::studio_host::{SponsorLayerSpec, StudioHost};
use crate::{Engine, EngineError, now};

const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(5);
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Maximum raw sponsor image upload size (10 MiB).
pub const MAX_SPONSOR_IMAGE_BYTES: usize = card::MAX_IMAGE_BYTES;

#[derive(Debug, Clone)]
enum PendingEvent {
    StreamStarted { mono: u64, wall_ms: i64 },
    StreamStopped { mono: u64, wall_ms: i64 },
    OopsCut { mono: u64, cut_end_mono: u64, wall_ms: i64, cut_ms: u64, target_gen: u64 },
}

/// Writes that must still reach the database: pictures Oops took back, and streams' totals.
#[derive(Debug, Default)]
struct Owed {
    clears: Vec<repo::ShowingCheckpoint>,
    sessions: Vec<SessionSnapshot>,
}

#[derive(Debug)]
pub(crate) struct Sponsors {
    rt: Mutex<SponsorTracker>,
    wake: Notify,
    op: tokio::sync::Mutex<()>,
    pending: Mutex<VecDeque<PendingEvent>>,
    start_mono: tokio::time::Instant,
    layer_applied: AtomicBool,
    was_live: AtomicBool,
    prelive_notice_sent: AtomicBool,
    studio_stopped_mono: Mutex<Option<u64>>,
    oops_gen: AtomicU64,
    oops_flushed: tokio::sync::watch::Sender<u64>,
    /// What the database refused: tried again on every look, and before any report is read.
    owed: Mutex<Owed>,
    prev_golive_platforms: Mutex<BTreeSet<String>>,
    stale_viewer_block: Mutex<[Option<u64>; 3]>,
    #[cfg(test)]
    test_sending_override: Mutex<Option<BTreeSet<String>>>,
}

impl Default for Sponsors {
    fn default() -> Self {
        Self::new()
    }
}

impl Sponsors {
    pub(crate) fn new() -> Self {
        let (oops_flushed, _) = tokio::sync::watch::channel(0);
        Self {
            rt: Mutex::new(SponsorTracker::new()),
            wake: Notify::new(),
            op: tokio::sync::Mutex::new(()),
            pending: Mutex::new(VecDeque::new()),
            start_mono: tokio::time::Instant::now(),
            layer_applied: AtomicBool::new(false),
            was_live: AtomicBool::new(false),
            prelive_notice_sent: AtomicBool::new(false),
            studio_stopped_mono: Mutex::new(None),
            oops_gen: AtomicU64::new(0),
            oops_flushed,
            owed: Mutex::default(),
            prev_golive_platforms: Mutex::new(BTreeSet::new()),
            stale_viewer_block: Mutex::new([None; 3]),
            #[cfg(test)]
            test_sending_override: Mutex::new(None),
        }
    }

    fn mono_ms(&self) -> u64 {
        u64::try_from(self.start_mono.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn has_pending_oops(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|ev| matches!(ev, PendingEvent::OopsCut { .. }))
    }

    fn owes_writes(&self) -> bool {
        let owed = self.owed.lock().unwrap_or_else(|p| p.into_inner());
        !owed.clears.is_empty() || !owed.sessions.is_empty()
    }

    fn pop_pending(&self) -> Option<PendingEvent> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).pop_front()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SponsorInput {
    pub name: String,
    #[serde(default = "default_label")]
    pub label: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default = "default_position")]
    pub position: String,
    #[serde(default = "default_size")]
    pub size: String,
    #[serde(default)]
    pub place: Option<SponsorPlace>,
    #[serde(default)]
    pub every_min: Option<u32>,
    #[serde(default = "default_show_s")]
    pub show_s: u32,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_label() -> String {
    "ad".into()
}
fn default_position() -> String {
    "bottom_right".into()
}
fn default_size() -> String {
    "medium".into()
}
fn default_show_s() -> u32 {
    15
}
fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SponsorReportSummary {
    pub session_id: String,
    pub sponsor_id: String,
    pub sponsor: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub shown: u32,
    pub planned: u32,
    pub seconds: BTreeMap<String, u64>,
}

fn invalid_input(msg: impl Into<String>) -> EngineError {
    EngineError::Refused {
        status: 400,
        code: "invalid_input",
        message: msg.into(),
        hint: "Check the sponsor fields and try again.".into(),
        retry_after: None,
    }
}

fn not_ready_err(msg: impl Into<String>, hint: &'static str) -> EngineError {
    EngineError::Refused { status: 409, code: "not_ready", message: msg.into(), hint: hint.into(), retry_after: None }
}

fn not_found_err(code: &'static str, msg: &'static str) -> EngineError {
    EngineError::Refused { status: 404, code, message: msg.into(), hint: String::new(), retry_after: None }
}

struct ValidatedInput {
    name: String,
    label: SponsorLabel,
    language: SponsorLang,
    position: SponsorPosition,
    size: SponsorSize,
    place: Option<String>,
    every_min: Option<u32>,
    show_s: u32,
    enabled: bool,
}

fn validate_input(input: SponsorInput, fallback_lang: &str) -> Result<ValidatedInput, EngineError> {
    let name = validate_name(&input.name).map_err(invalid_input)?;
    let label = SponsorLabel::parse(&input.label).map_err(invalid_input)?;
    let language = match input.language.as_deref() {
        Some(raw) => SponsorLang::parse(raw).map_err(invalid_input)?,
        None => SponsorLang::from_locale_tag(fallback_lang),
    };
    let position = SponsorPosition::parse(&input.position).map_err(invalid_input)?;
    let size = SponsorSize::parse(&input.size).map_err(invalid_input)?;
    let place = input.place.map(|p| serde_json::to_string(&p)).transpose().map_err(|e| invalid_input(e.to_string()))?;
    let every_min = validate_every_min(input.every_min).map_err(invalid_input)?;
    let show_s = validate_show_s(input.show_s).map_err(invalid_input)?;
    Ok(ValidatedInput { name, label, language, position, size, place, every_min, show_s, enabled: input.enabled })
}

fn to_config(r: repo::SponsorRow) -> Option<SponsorConfig> {
    SponsorConfig::from_row(&r)
}

#[cfg(test)]
fn collect_sending_platforms(engine: &Engine) -> BTreeSet<String> {
    if let Some(ov) = &*engine.inner.sponsors.test_sending_override.lock().unwrap_or_else(|p| p.into_inner()) {
        return ov.clone();
    }
    engine.golive_studio_main_sending_platforms()
}

fn collect_sending_platforms_for(engine: &Engine, studio_running: bool) -> BTreeSet<String> {
    #[cfg(test)]
    if let Some(ov) = &*engine.inner.sponsors.test_sending_override.lock().unwrap_or_else(|p| p.into_inner()) {
        return ov.clone();
    }
    if !studio_running {
        return BTreeSet::new();
    }
    engine.golive_studio_main_sending_platforms()
}

fn platform_idx_for_key(key: &str) -> Option<usize> {
    match key {
        "twitch" => Some(0),
        "youtube" => Some(1),
        "kick" => Some(2),
        _ => None,
    }
}

fn has_test_sending_override(engine: &Engine) -> bool {
    #[cfg(test)]
    {
        engine.inner.sponsors.test_sending_override.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }
    #[cfg(not(test))]
    {
        let _ = engine;
        false
    }
}

async fn collect_tick_input(engine: &Engine, studio_host: Option<&std::sync::Arc<dyn StudioHost>>) -> TickInput {
    let (studio_running, oops_covering, sponsor_layer_active) = match studio_host {
        Some(h) => {
            let st = h.status().await;
            (st.running, h.oops_covering(), st.sponsor_layer_active)
        }
        None => (false, false, None),
    };
    let sending_platforms = collect_sending_platforms_for(engine, studio_running);
    let session_live = if has_test_sending_override(engine) {
        !sending_platforms.is_empty()
    } else {
        !sending_platforms.is_empty() || (studio_running && engine.golive_studio_main_session_live())
    };
    let dest_names = engine.golive_sponsor_dest_names();

    let (studio_stopped, layer_missing_on_studio) = {
        let rt = engine.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
        let active = rt.active_sponsor().is_some();
        let stopped = active && !studio_running;
        let missing = if active && studio_running && sponsor_layer_active == Some(false) {
            engine.inner.sponsors.layer_applied.store(false, Ordering::Release);
            true
        } else {
            false
        };
        (stopped, missing)
    };

    // Point 5: prevent old viewer counts after a platform stops/fails from being sampled on reconnect
    // until a fresh ViewerCount event updates `viewer_fresh_gens`.
    let fresh_gens = engine.viewer_fresh_gens();
    let golive_active = engine.golive_viewer_active_ids();
    let cfg = engine.golive_config();
    let golive_active_plats = crate::viewers::golive_active_platforms_from(&golive_active, &cfg.destinations);
    {
        let mut prev = engine.inner.sponsors.prev_golive_platforms.lock().unwrap_or_else(|p| p.into_inner());
        let mut block = engine.inner.sponsors.stale_viewer_block.lock().unwrap_or_else(|p| p.into_inner());
        let now_active_set: BTreeSet<String> = [
            golive_active_plats[0].then(|| "twitch".to_string()),
            golive_active_plats[1].then(|| "youtube".to_string()),
            golive_active_plats[2].then(|| "kick".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect();
        for gone in prev.difference(&now_active_set) {
            if let Some(idx) = platform_idx_for_key(gone) {
                block[idx] = Some(fresh_gens[idx]);
            }
        }
        for (idx, b) in block.iter_mut().enumerate() {
            if let Some(gen_at_stop) = *b
                && fresh_gens[idx] != gen_at_stop
            {
                *b = None;
            }
        }
        *prev = now_active_set;
    }

    let (viewers, brb_active) = {
        let block = *engine.inner.sponsors.stale_viewer_block.lock().unwrap_or_else(|p| p.into_inner());
        let viewers_map = {
            let st = engine.state();
            st.viewers
                .iter()
                .filter_map(|(p, c)| {
                    let key = crate::platform_key(*p);
                    if let Some(idx) = platform_idx_for_key(key)
                        && block[idx].is_some_and(|g| fresh_gens[idx] == g)
                    {
                        return None;
                    }
                    Some((key.to_string(), *c))
                })
                .collect::<BTreeMap<String, u64>>()
        };
        let brb = !engine.studio().brb_holds.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
        (viewers_map, brb)
    };

    let alert_on_screen = engine.inner.queue.lock().await.playing().is_some();

    let blockers = Blockers { oops_active: oops_covering, brb_active, alert_on_screen };

    let visibility = if studio_running
        && engine.inner.sponsors.layer_applied.load(Ordering::Acquire)
        && !blockers.oops_active
        && !blockers.brb_active
    {
        Some(LayerVisibility::full_program((1920, 1080)))
    } else {
        None
    };

    let studio_recording = !session_live
        && match studio_host {
            Some(h) => h.local_capture_block().recording,
            None => false,
        };

    TickInput {
        stream_live: session_live,
        recording_only: studio_recording && sending_platforms.is_empty(),
        studio_stopped,
        layer_missing_on_studio,
        sending_platforms,
        dest_names,
        viewers,
        blockers,
        visibility,
        wall_ms: now().0,
    }
}

async fn apply_actions(
    engine: &Engine,
    host: Option<&std::sync::Arc<dyn StudioHost>>,
    mut actions: TickActions,
    expected_oops_gen: Option<u64>,
) {
    let mut aborted_showing_id: Option<String> = None;

    // 1. Update Studio overlay layer FIRST (Findings 2, 16, 19).
    if actions.layer_changed {
        match actions.desired_layer.take() {
            Some(sp) => {
                let gen_before =
                    expected_oops_gen.unwrap_or_else(|| engine.inner.sponsors.oops_gen.load(Ordering::Acquire));
                let applied_ok = if let Some(h) = host {
                    let sp_id = sp.id.clone();
                    match engine.db(move |s| repo::load_image(s, &sp_id)).await {
                        Ok((_mime, bytes)) => {
                            let spec = SponsorLayerSpec {
                                image_bytes: bytes,
                                disclosure_label: sp.disclosure_label().to_string(),
                                position: sp.position,
                                size: sp.size,
                                place: sp.place,
                            };
                            match h.set_sponsor_layer(Some(spec)).await {
                                Ok(()) => {
                                    let brb_now =
                                        !engine.studio().brb_holds.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
                                    let oops_intervened = engine.inner.sponsors.oops_gen.load(Ordering::Acquire)
                                        != gen_before
                                        || h.oops_covering()
                                        || engine.inner.sponsors.has_pending_oops()
                                        || brb_now;
                                    if oops_intervened {
                                        engine.inner.sponsors.layer_applied.store(false, Ordering::Release);
                                        let _ = h.set_sponsor_layer(None).await;
                                        aborted_showing_id = Some(sp.id.clone());
                                        false
                                    } else {
                                        engine.inner.sponsors.layer_applied.store(true, Ordering::Release);
                                        let applied_mono = engine.inner.sponsors.mono_ms();
                                        engine
                                            .inner
                                            .sponsors
                                            .rt
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .note_layer_applied(applied_mono, now().0);
                                        true
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(%e, sponsor_id = %sp.id, "sponsor layer draw failed");
                                    engine.inner.sponsors.layer_applied.store(false, Ordering::Release);
                                    aborted_showing_id = Some(sp.id.clone());
                                    false
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(%e, sponsor_id = %sp.id, "sponsor image read failed");
                            engine.inner.sponsors.layer_applied.store(false, Ordering::Release);
                            aborted_showing_id = Some(sp.id.clone());
                            false
                        }
                    }
                } else {
                    engine.inner.sponsors.layer_applied.store(false, Ordering::Release);
                    aborted_showing_id = Some(sp.id.clone());
                    false
                };
                if !applied_ok && let Some(sp_id) = aborted_showing_id.as_deref() {
                    let mono = engine.inner.sponsors.mono_ms();
                    let abort_act =
                        engine.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner()).abort_unapplied_showing(
                            sp_id,
                            mono,
                            now().0,
                        );
                    actions.showing_to_capture_screenshot = None;
                    // Drop unshown initial checkpoint for aborted showing so zero 0s orphan rows hit DB.
                    actions.dirty_showings.retain(|ck| ck.sponsor_id != sp_id || !ck.seconds.is_empty());
                    actions.dirty_showings.extend(abort_act.dirty_showings);
                    actions.dirty_sessions.extend(abort_act.dirty_sessions);
                    if abort_act.state_changed {
                        actions.state_changed = true;
                    }
                }
            }
            None => {
                engine.inner.sponsors.layer_applied.store(false, Ordering::Release);
                if let Some(h) = host {
                    let _ = h.set_sponsor_layer(None).await;
                }
            }
        }
    }

    // 2. Partition showing checkpoints: normal checkpoints BEFORE screenshot (FK parent),
    // `clear_screenshot` deletions AFTER screenshot capture so Oops always wins under `op`.
    let (clear_showings, normal_showings): (Vec<_>, Vec<_>) =
        actions.dirty_showings.into_iter().partition(|ck| ck.clear_screenshot);

    for ck in normal_showings {
        if let Err(e) = engine.db(move |s| repo::upsert_showing(s, &ck)).await {
            tracing::warn!(%e, "couldn't checkpoint sponsor showing");
        }
    }

    // 3. Screenshot capture with pre/post `oops_gen` guard (Privacy Finding 1).
    if let Some(showing_id) = actions.showing_to_capture_screenshot
        && engine.inner.sponsors.layer_applied.load(Ordering::Acquire)
        && !engine.inner.sponsors.has_pending_oops()
        && let Some(h) = host
        && !h.oops_covering()
    {
        let gen_before_shot = engine.inner.sponsors.oops_gen.load(Ordering::Acquire);
        if expected_oops_gen.is_none_or(|g| gen_before_shot == g) {
            match h.sponsor_screenshot_jpeg().await {
                Ok(jpeg) if !jpeg.is_empty() => {
                    let oops_during_shot = engine.inner.sponsors.oops_gen.load(Ordering::Acquire) != gen_before_shot
                        || engine.inner.sponsors.has_pending_oops()
                        || h.oops_covering()
                        || !engine.inner.sponsors.layer_applied.load(Ordering::Acquire);
                    if oops_during_shot {
                        tracing::debug!(showing_id = %showing_id, "discarded sponsor screenshot captured during Oops");
                    } else {
                        let id_for_db = showing_id.clone();
                        if let Err(e) =
                            engine.db(move |s| repo::save_showing_screenshot(s, &id_for_db, "image/jpeg", &jpeg)).await
                        {
                            tracing::warn!(%e, showing_id = %showing_id, "couldn't save sponsor showing screenshot");
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(%e, showing_id = %showing_id, "sponsor program screenshot failed"),
            }
        }
    }

    // 4. Remove the pictures Oops took back (AFTER any capture step under the same `op` lock) and
    // save the streams' totals.
    let _ = engine.write_sponsor_totals(clear_showings, actions.dirty_sessions).await;

    // 5. Broadcast live UI view after DB & Studio match.
    if actions.state_changed {
        let view = engine.sponsors_state();
        engine.send_live(LiveFrame::new("sponsors", &view));
    }
}

fn map_store_err(e: StoreError) -> EngineError {
    match e {
        StoreError::NotFound(_) => not_found_err("sponsor_not_found", "There's no sponsor with that id."),
        StoreError::Conflict(msg) => EngineError::Refused {
            status: 409,
            code: "limit_reached",
            message: msg,
            hint: "Delete an unused sponsor before adding another.".into(),
            retry_after: None,
        },
        other => EngineError::Store(other),
    }
}

impl Engine {
    /// Restores sponsors from disk and closes any crashed open showings cleanly.
    pub(crate) async fn load_sponsors(&self) {
        if let Err(e) = self.db(repo::close_open_on_startup).await {
            tracing::warn!(%e, "couldn't close open sponsor showings on startup");
        }
        match self.db(repo::list).await {
            Ok(rows) => {
                let configs: Vec<SponsorConfig> = rows.into_iter().filter_map(to_config).collect();
                let mono = self.inner.sponsors.mono_ms();
                let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
                let _ = rt.sync_sponsors(configs, mono, now().0);
            }
            Err(e) => tracing::warn!(%e, "couldn't load sponsors from store"),
        }
    }

    pub(crate) fn wake_sponsors(&self) {
        self.inner.sponsors.wake.notify_one();
    }

    pub(crate) fn wake_sponsors_if_active(&self) {
        let active = {
            let rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            !rt.sponsors().is_empty() || rt.active_sponsor().is_some() || rt.has_open_session()
        };
        if active {
            self.wake_sponsors();
        }
    }

    pub(crate) fn on_sponsor_studio_stream_started(&self) {
        *self.inner.sponsors.studio_stopped_mono.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let mono = self.inner.sponsors.mono_ms();
        self.inner
            .sponsors
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(PendingEvent::StreamStarted { mono, wall_ms: now().0 });
        self.wake_sponsors();
    }

    pub(crate) fn on_sponsor_studio_stream_stopped(&self) {
        let mono = self.inner.sponsors.mono_ms();
        *self.inner.sponsors.studio_stopped_mono.lock().unwrap_or_else(|p| p.into_inner()) = Some(mono);
        self.inner.sponsors.layer_applied.store(false, Ordering::Release);
        if let Ok(host) = self.studio_host() {
            host.clear_sponsor_layer_now();
        }
        self.inner
            .sponsors
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(PendingEvent::StreamStopped { mono, wall_ms: now().0 });
        self.wake_sponsors();
    }

    /// Writes what is owed from before plus these; what fails stays owed. Call it under `op`.
    async fn write_sponsor_totals(
        &self,
        clears: Vec<repo::ShowingCheckpoint>,
        sessions: Vec<SessionSnapshot>,
    ) -> Result<(), EngineError> {
        // Newer numbers of the same showing or stream replace the owed ones.
        let owed = {
            let mut owed = std::mem::take(&mut *self.inner.sponsors.owed.lock().unwrap_or_else(|p| p.into_inner()));
            owed.clears.retain(|o| clears.iter().all(|n| n.id != o.id));
            owed.sessions
                .retain(|o| sessions.iter().all(|n| (&n.session_id, &n.sponsor_id) != (&o.session_id, &o.sponsor_id)));
            owed.clears.extend(clears);
            owed.sessions.extend(sessions);
            owed
        };
        let mut out = Ok(());
        for ck in owed.clears {
            let row = ck.clone();
            if let Err(e) = self.db(move |s| repo::upsert_showing(s, &row)).await {
                tracing::warn!(%e, "couldn't clear sponsor showing screenshot; trying again soon");
                self.inner.sponsors.owed.lock().unwrap_or_else(|p| p.into_inner()).clears.push(ck);
                out = Err(e);
            }
        }
        for sess in owed.sessions {
            let row = sess.clone();
            let saved = self
                .db(move |s| {
                    repo::upsert_session_with_dest_names(
                        s,
                        &row.session_id,
                        &row.sponsor_id,
                        &row.sponsor_name,
                        &row.sponsor_label,
                        &row.sponsor_language,
                        row.started_at,
                        row.ended_at,
                        row.shown,
                        row.planned,
                        &row.seconds,
                        &row.viewers,
                        &row.dest_names,
                    )
                })
                .await;
            if let Err(e) = saved {
                tracing::warn!(%e, "couldn't save sponsor session; trying again soon");
                self.inner.sponsors.owed.lock().unwrap_or_else(|p| p.into_inner()).sessions.push(sess);
                out = Err(e);
            }
        }
        out
    }

    async fn wait_oops_flushed(&self) {
        let target = self.inner.sponsors.oops_gen.load(Ordering::Acquire);
        if *self.inner.sponsors.oops_flushed.borrow() >= target {
            return;
        }
        let mut rx = self.inner.sponsors.oops_flushed.subscribe();
        let _ = rx.wait_for(|&v| v >= target).await;
    }

    fn advance_oops_flushed(&self, target_gen: u64) {
        let _ = self.inner.sponsors.oops_flushed.send_if_modified(|cur| {
            if *cur < target_gen {
                *cur = target_gen;
                true
            } else {
                false
            }
        });
    }

    /// Drains all queued stream/Oops events in strict FIFO order while holding `sponsors.op` (Finding 2).
    async fn drain_pending_locked(&self, _op: &tokio::sync::MutexGuard<'_, ()>) {
        let host = self.studio_host().ok();
        while let Some(ev) = self.inner.sponsors.pop_pending() {
            match ev {
                PendingEvent::StreamStarted { mono, wall_ms } => {
                    let dest_names = self.golive_sponsor_dest_names();
                    let (prev_live, actions, has_enabled) = {
                        let prev = self.inner.sponsors.was_live.swap(true, Ordering::AcqRel);
                        let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
                        let act = rt.on_stream_started(mono, wall_ms, dest_names);
                        let enabled = rt.sponsors().iter().any(|s| s.enabled && s.has_image);
                        (prev, act, enabled)
                    };
                    if !prev_live && has_enabled {
                        self.send_live(LiveFrame::new(
                            "notice",
                            &Notice::new(NoticeLevel::Info, PRE_LIVE_REMINDER).key("sponsor_disclosure"),
                        ));
                    }
                    apply_actions(self, host.as_ref(), actions, None).await;
                }
                PendingEvent::StreamStopped { mono, wall_ms } => {
                    let actions = {
                        self.inner.sponsors.was_live.store(false, Ordering::Release);
                        let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
                        rt.on_stream_stopped(mono, wall_ms)
                    };
                    {
                        self.inner.sponsors.prev_golive_platforms.lock().unwrap_or_else(|p| p.into_inner()).clear();
                        *self.inner.sponsors.stale_viewer_block.lock().unwrap_or_else(|p| p.into_inner()) = [None; 3];
                    }
                    apply_actions(self, host.as_ref(), actions, None).await;
                }
                PendingEvent::OopsCut { mono, cut_end_mono, wall_ms, cut_ms, target_gen } => {
                    let mut actions = {
                        let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
                        rt.apply_oops_cut_at(mono, cut_end_mono, wall_ms, cut_ms)
                    };
                    if self.inner.sponsors.layer_applied.load(Ordering::Acquire) {
                        actions.layer_changed = true;
                        actions.desired_layer = None;
                    }
                    apply_actions(self, host.as_ref(), actions, None).await;
                    self.advance_oops_flushed(target_gen);
                }
            }
        }
    }

    async fn close_empty_sponsor_session_if_offline(&self) {
        let has_open_session = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner()).has_open_session();
        if !has_open_session && self.inner.sponsors.pending.lock().unwrap_or_else(|p| p.into_inner()).is_empty() {
            return;
        }
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        self.close_empty_sponsor_session_if_offline_locked().await;
    }

    async fn close_empty_sponsor_session_if_offline_locked(&self) {
        let has_open_session = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner()).has_open_session();
        if !has_open_session {
            return;
        }
        // Only check sending platforms (never locks alert queue or polls Studio status when sponsor list is empty).
        let still_live = {
            #[cfg(test)]
            let ov = self.inner.sponsors.test_sending_override.lock().unwrap_or_else(|p| p.into_inner()).clone();
            #[cfg(not(test))]
            let ov: Option<BTreeSet<String>> = None;
            match ov {
                Some(set) => !set.is_empty(),
                None => {
                    !self.golive_studio_main_sending_platforms().is_empty() || self.golive_studio_main_session_live()
                }
            }
        };
        if still_live {
            return;
        }
        let actions = {
            let mono = self.inner.sponsors.mono_ms();
            let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            if rt.sponsors().is_empty() && rt.active_sponsor().is_none() && rt.has_open_session() {
                self.inner.sponsors.was_live.store(false, Ordering::Release);
                Some(rt.close_session_when_empty(mono, now().0))
            } else {
                None
            }
        };
        if let Some(act) = actions {
            let host = self.studio_host().ok();
            apply_actions(self, host.as_ref(), act, None).await;
        }
    }

    fn queue_oops_cut(&self, cut_ms: u64, hide_immediately: bool) {
        let target_gen = self.inner.sponsors.oops_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let mono = self.inner.sponsors.mono_ms();
        let cut_end = (*self.inner.sponsors.studio_stopped_mono.lock().unwrap_or_else(|p| p.into_inner()))
            .map_or(mono, |s| s.min(mono));
        if hide_immediately {
            self.inner.sponsors.layer_applied.store(false, Ordering::Release);
            if let Ok(host) = self.studio_host() {
                host.clear_sponsor_layer_now();
            }
        }
        self.inner.sponsors.pending.lock().unwrap_or_else(|p| p.into_inner()).push_back(PendingEvent::OopsCut {
            mono,
            cut_end_mono: cut_end,
            wall_ms: now().0,
            cut_ms,
            target_gen,
        });
        // Without a runtime here the event stays queued: the loop takes it, saved screenshot and all.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let engine = self.clone();
            handle.spawn(async move {
                let _op = engine.inner.sponsors.op.lock().await;
                engine.drain_pending_locked(&_op).await;
                engine.wake_sponsors();
            });
        }
        self.wake_sponsors();
    }

    /// Deducts Oops cut duration immediately and clears any active sponsor layer from Studio.
    pub(crate) fn on_sponsor_oops_cut(&self, cut_ms: u64) {
        self.queue_oops_cut(cut_ms, true);
    }

    /// Cuts unsent delayed stream material dropped by stop/replace like Oops (Point 3).
    pub(crate) fn on_sponsor_delay_discarded(&self, cut_ms: u64) {
        if cut_ms > 0 {
            self.queue_oops_cut(cut_ms, true);
        }
    }

    /// Drives one synchronous tick of the Sponsor Desk timer and counter (used by background loop & paused-clock tests).
    pub(crate) async fn tick_sponsors_once(&self) {
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        if self.inner.sponsors.owes_writes() {
            let _ = self.write_sponsor_totals(Vec::new(), Vec::new()).await;
        }
        let is_empty = {
            let rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            rt.sponsors().is_empty() && rt.active_sponsor().is_none()
        };
        if is_empty {
            self.close_empty_sponsor_session_if_offline_locked().await;
            self.drain_pending_locked(&_op).await;
            return;
        }
        let gen_before = self.inner.sponsors.oops_gen.load(Ordering::Acquire);
        let host = self.studio_host().ok();
        let input = collect_tick_input(self, host.as_ref()).await;
        let now_live = input.stream_live;
        let maybe_tick = {
            let mono = self.inner.sponsors.mono_ms();
            let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            if self.inner.sponsors.oops_gen.load(Ordering::Acquire) != gen_before
                || self.inner.sponsors.has_pending_oops()
            {
                None
            } else {
                let prev_live = self.inner.sponsors.was_live.swap(now_live, Ordering::AcqRel);
                let act = rt.tick(mono, input);
                let enabled = rt.sponsors().iter().any(|s| s.enabled && s.has_image);
                Some((prev_live, act, enabled))
            }
        };
        if let Some((prev_live, actions, has_enabled)) = maybe_tick {
            if now_live && !prev_live && has_enabled {
                self.send_live(LiveFrame::new(
                    "notice",
                    &Notice::new(NoticeLevel::Info, PRE_LIVE_REMINDER).key("sponsor_disclosure"),
                ));
            }
            apply_actions(self, host.as_ref(), actions, Some(gen_before)).await;
        }
        // Drain any Oops/stop events that arrived while awaiting Studio/DB above BEFORE releasing `op`.
        self.drain_pending_locked(&_op).await;
    }

    pub fn sponsors_state(&self) -> SponsorsStateView {
        self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner()).view()
    }

    pub async fn sponsor_create(&self, input: SponsorInput) -> Result<SponsorConfig, EngineError> {
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        let lang_pref = self.settings().language;
        let v = validate_input(input, &lang_pref)?;
        let created = self
            .db(move |s| {
                repo::create(
                    s,
                    SponsorNew {
                        name: v.name,
                        label: v.label.as_str().to_string(),
                        language: v.language.as_str().to_string(),
                        position: v.position.as_str().to_string(),
                        size: v.size.as_str().to_string(),
                        place: v.place,
                        every_min: v.every_min,
                        show_s: v.show_s,
                        enabled: v.enabled,
                    },
                )
            })
            .await
            .map_err(|e| match e {
                EngineError::Store(se) => map_store_err(se),
                other => other,
            })?;
        let cfg = to_config(created).ok_or_else(|| EngineError::Internal("invalid stored sponsor row".into()))?;
        self.sync_sponsors_from_db().await?;
        Ok(cfg)
    }

    pub async fn sponsor_update(&self, id: &str, input: SponsorInput) -> Result<SponsorConfig, EngineError> {
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        let lang_pref = self.settings().language;
        let v = validate_input(input, &lang_pref)?;
        let id_owned = id.to_string();
        let updated = self
            .db(move |s| {
                repo::update(
                    s,
                    &id_owned,
                    SponsorUpdate {
                        name: v.name,
                        label: v.label.as_str().to_string(),
                        language: v.language.as_str().to_string(),
                        position: v.position.as_str().to_string(),
                        size: v.size.as_str().to_string(),
                        place: v.place,
                        every_min: v.every_min,
                        show_s: v.show_s,
                        enabled: v.enabled,
                    },
                )
            })
            .await
            .map_err(|e| match e {
                EngineError::Store(se) => map_store_err(se),
                other => other,
            })?;
        let cfg = to_config(updated).ok_or_else(|| EngineError::Internal("invalid stored sponsor row".into()))?;
        self.sync_sponsors_from_db().await?;
        if cfg.enabled && cfg.has_image && !self.inner.sponsors.was_live.load(Ordering::Acquire) {
            self.maybe_send_prelive_notice();
        }
        Ok(cfg)
    }

    pub async fn sponsor_delete(&self, id: &str) -> Result<(), EngineError> {
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        let id_owned = id.to_string();
        self.db(move |s| repo::delete(s, &id_owned)).await.map_err(|e| match e {
            EngineError::Store(se) => map_store_err(se),
            other => other,
        })?;
        self.sync_sponsors_from_db().await?;
        Ok(())
    }

    pub async fn sponsor_save_image(
        &self,
        id: &str,
        content_type: Option<&str>,
        bytes: Vec<u8>,
    ) -> Result<SponsorConfig, EngineError> {
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        let id_check = id.to_string();
        let existing = self.db(move |s| repo::get(s, &id_check)).await?;
        if existing.is_none() {
            return Err(not_found_err("sponsor_not_found", "There's no sponsor with that id."));
        }
        let ct = content_type.map(str::to_string);
        let bytes_for_check = bytes;
        let validated = tokio::task::spawn_blocking(move || {
            let res = card::validate_image_bytes(ct.as_deref(), &bytes_for_check);
            res.map(|(fmt, _, _)| (fmt, bytes_for_check))
        })
        .await
        .map_err(|e| EngineError::Internal(format!("image validation failed: {e}")))?;

        let (fmt, raw) = match validated {
            Ok(v) => v,
            Err(card::SponsorImageError::TooLarge) => {
                return Err(EngineError::Refused {
                    status: 413,
                    code: "too_large",
                    message: "Sponsor picture is over the 10 MB limit.".into(),
                    hint: "Shrink the picture below 10 MB and upload again.".into(),
                    retry_after: None,
                });
            }
            Err(card::SponsorImageError::UnsupportedType(msg)) => {
                return Err(EngineError::Refused {
                    status: 415,
                    code: "unsupported_type",
                    message: msg,
                    hint: "Use a still PNG, JPEG or WebP file.".into(),
                    retry_after: None,
                });
            }
            Err(card::SponsorImageError::Corrupt(msg)) => {
                return Err(EngineError::Refused {
                    status: 422,
                    code: "image_unreadable",
                    message: msg,
                    hint: "Export the picture again as a valid PNG, JPEG or WebP.".into(),
                    retry_after: None,
                });
            }
        };

        let id_owned = id.to_string();
        let mime = fmt.mime().to_string();
        let saved = self.db(move |s| repo::save_image(s, &id_owned, &mime, &raw)).await.map_err(|e| match e {
            EngineError::Store(se) => map_store_err(se),
            other => other,
        })?;
        let cfg = to_config(saved).ok_or_else(|| EngineError::Internal("invalid stored sponsor row".into()))?;
        self.sync_sponsors_from_db().await?;
        if cfg.enabled && !self.inner.sponsors.was_live.load(Ordering::Acquire) {
            self.maybe_send_prelive_notice();
        }
        Ok(cfg)
    }

    pub async fn sponsor_image(&self, id: &str) -> Result<(String, Vec<u8>), EngineError> {
        let id_owned = id.to_string();
        self.db(move |s| repo::load_image(s, &id_owned)).await.map_err(|e| match e {
            EngineError::Store(StoreError::NotFound(what)) => {
                if what == "sponsor image" {
                    not_found_err("image_not_found", "This sponsor has no picture yet.")
                } else {
                    not_found_err("sponsor_not_found", "There's no sponsor with that id.")
                }
            }
            other => other,
        })
    }

    pub async fn sponsor_show(&self, id: &str) -> Result<SponsorsStateView, EngineError> {
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        let host = self.studio_host().map_err(|_| {
            not_ready_err(
                "Ferrocast Studio isn't running, so a sponsor layer can't be shown.",
                "Switch from OBS to Ferrocast Studio and start the Studio to show sponsors.",
            )
        })?;
        if !host.status().await.running {
            return Err(not_ready_err(
                "Ferrocast Studio isn't running yet, so a sponsor layer can't be shown.",
                "Start Ferrocast Studio first.",
            ));
        }

        let oops_covering = host.oops_covering();
        let brb_active = !self.studio().brb_holds.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
        if oops_covering {
            return Err(not_ready_err(
                "Sponsors can't be shown while Oops is covering the stream.",
                "Wait until Oops finishes before showing a sponsor.",
            ));
        }
        if brb_active {
            return Err(not_ready_err(
                "Sponsors can't be shown while Be Right Back is active.",
                "Leave Be Right Back before showing a sponsor.",
            ));
        }

        let sponsor_cfg = {
            let rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            rt.sponsors()
                .iter()
                .find(|s| s.id == id)
                .cloned()
                .ok_or_else(|| not_found_err("sponsor_not_found", "There's no sponsor with that id."))?
        };
        if !sponsor_cfg.has_image {
            return Err(not_ready_err(
                "This sponsor needs a picture before it can go on air.",
                "Upload a PNG, JPEG or WebP picture for the sponsor first.",
            ));
        }

        let id_for_db = id.to_string();
        let (_mime, bytes) = self.db(move |s| repo::load_image(s, &id_for_db)).await.map_err(|_| {
            not_ready_err(
                "This sponsor needs a picture before it can go on air.",
                "Upload a PNG, JPEG or WebP picture for the sponsor first.",
            )
        })?;

        let gen_before = self.inner.sponsors.oops_gen.load(Ordering::Acquire);
        let spec = SponsorLayerSpec {
            image_bytes: bytes,
            disclosure_label: sponsor_cfg.disclosure_label().to_string(),
            position: sponsor_cfg.position,
            size: sponsor_cfg.size,
            place: sponsor_cfg.place,
        };
        if host.set_sponsor_layer(Some(spec)).await.is_err() {
            return Err(not_ready_err(
                "Ferrocast Studio isn't ready to draw a sponsor layer.",
                "Use Ferrocast Studio with a collection loaded before showing a sponsor.",
            ));
        }

        // Re-check blockers AFTER async layer upload (Finding 2): if Oops or BRB fired mid-upload, clear at once!
        let oops_now = self.inner.sponsors.oops_gen.load(Ordering::Acquire) != gen_before
            || host.oops_covering()
            || self.inner.sponsors.has_pending_oops();
        let brb_now = !self.studio().brb_holds.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
        if oops_now || brb_now {
            self.inner.sponsors.layer_applied.store(false, Ordering::Release);
            let _ = host.set_sponsor_layer(None).await;
            self.drain_pending_locked(&_op).await;
            return Err(if oops_now {
                not_ready_err(
                    "Sponsors can't be shown while Oops is covering the stream.",
                    "Wait until Oops finishes before showing a sponsor.",
                )
            } else {
                not_ready_err(
                    "Sponsors can't be shown while Be Right Back is active.",
                    "Leave Be Right Back before showing a sponsor.",
                )
            });
        }
        self.inner.sponsors.layer_applied.store(true, Ordering::Release);

        let live_now = !collect_sending_platforms_for(self, true).is_empty() || self.golive_studio_main_session_live();
        let dest_names = if live_now { self.golive_sponsor_dest_names() } else { BTreeMap::new() };

        let actions = {
            let mono = self.inner.sponsors.mono_ms();
            let now_wall = now().0;
            let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            let mut start_act = if live_now && !rt.has_open_session() {
                self.inner.sponsors.was_live.store(true, Ordering::Release);
                Some(rt.on_stream_started(mono, now_wall, dest_names))
            } else {
                None
            };
            let mut act = rt
                .request_show_now(
                    id,
                    true,
                    mono,
                    now_wall,
                    Blockers { oops_active: oops_now, brb_active: brb_now, alert_on_screen: false },
                )
                .map_err(|err| match err {
                    ShowRefused::NotFound => not_found_err("sponsor_not_found", "There's no sponsor with that id."),
                    ShowRefused::NotReady(msg) => {
                        not_ready_err(msg, "Check that Studio is running and the sponsor has a picture.")
                    }
                })?;
            rt.note_layer_applied(mono, now_wall);
            act.layer_changed = false;
            if let Some(sa) = start_act.take() {
                let mut merged_showings = sa.dirty_showings;
                merged_showings.extend(act.dirty_showings);
                act.dirty_showings = merged_showings;
                let mut merged_sessions = sa.dirty_sessions;
                merged_sessions.extend(act.dirty_sessions);
                act.dirty_sessions = merged_sessions;
                act.state_changed |= sa.state_changed;
            }
            act
        };
        apply_actions(self, Some(&host), actions, Some(gen_before)).await;
        self.drain_pending_locked(&_op).await;
        self.wake_sponsors();
        Ok(self.sponsors_state())
    }

    pub async fn sponsor_hide(&self) -> Result<SponsorsStateView, EngineError> {
        let _op = self.inner.sponsors.op.lock().await;
        self.drain_pending_locked(&_op).await;
        let host = self.studio_host().ok();
        let actions = {
            let mono = self.inner.sponsors.mono_ms();
            let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            rt.request_hide(mono, now().0)
        };
        apply_actions(self, host.as_ref(), actions, None).await;
        self.drain_pending_locked(&_op).await;
        self.wake_sponsors();
        Ok(self.sponsors_state())
    }

    pub async fn sponsor_reports(&self) -> Result<Vec<SponsorReportSummary>, EngineError> {
        {
            let _op = self.inner.sponsors.op.lock().await;
            self.drain_pending_locked(&_op).await;
            // A picture Oops took back must be gone before anything is read.
            self.write_sponsor_totals(Vec::new(), Vec::new()).await?;
        }
        self.wait_oops_flushed().await;
        let mut rows = self.db(repo::list_reports).await?;
        let live_extra = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner()).current_session_snapshots();
        let live_dest_names = self.golive_sponsor_dest_names();
        for snap in live_extra {
            if let Some(existing) =
                rows.iter_mut().find(|r| r.session_id == snap.session_id && r.sponsor_id == snap.sponsor_id)
            {
                existing.shown = snap.shown;
                existing.planned = snap.planned;
                existing.seconds = snap.seconds;
                for (k, v) in snap.dest_names {
                    existing.dest_names.entry(k).or_insert(v);
                }
            } else {
                rows.insert(
                    0,
                    repo::SponsorReportRow {
                        session_id: snap.session_id,
                        sponsor_id: snap.sponsor_id,
                        sponsor: snap.sponsor_name,
                        sponsor_label: snap.sponsor_label,
                        sponsor_language: snap.sponsor_language,
                        started_at: snap.started_at,
                        ended_at: snap.ended_at,
                        shown: snap.shown,
                        planned: snap.planned,
                        seconds: snap.seconds,
                        dest_names: snap.dest_names,
                        viewers: snap.viewers,
                    },
                );
            }
        }
        rows.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.session_id.cmp(&a.session_id))
                .then_with(|| a.sponsor_id.cmp(&b.sponsor_id))
        });
        Ok(rows
            .into_iter()
            .map(|mut r| {
                for (k, v) in &live_dest_names {
                    r.dest_names.entry(k.clone()).or_insert_with(|| v.clone());
                }
                SponsorReportSummary {
                    session_id: r.session_id,
                    sponsor_id: r.sponsor_id,
                    sponsor: r.sponsor,
                    started_at: r.started_at,
                    ended_at: r.ended_at,
                    shown: r.shown,
                    planned: r.planned,
                    seconds: format_summary_seconds(&r.seconds, &r.dest_names),
                }
            })
            .collect())
    }

    pub async fn sponsor_report_html(
        &self,
        session_id: &str,
        sponsor_id: &str,
    ) -> Result<(String, String), EngineError> {
        {
            let _op = self.inner.sponsors.op.lock().await;
            self.drain_pending_locked(&_op).await;
            // A picture Oops took back must be gone before anything is read.
            self.write_sponsor_totals(Vec::new(), Vec::new()).await?;
        }
        self.wait_oops_flushed().await;
        let sess = session_id.to_string();
        let sp = sponsor_id.to_string();
        let found = self.db(move |s| repo::get_report(s, &sess, &sp)).await?;
        let Some((mut session, showings)) = found else {
            return Err(not_found_err("report_not_found", "There's no sponsor report for that stream and sponsor."));
        };
        for (k, v) in self.golive_sponsor_dest_names() {
            session.dest_names.entry(k).or_insert(v);
        }
        tokio::task::spawn_blocking(move || (report_filename(&session), build_html_report(&session, &showings)))
            .await
            .map_err(|e| EngineError::Internal(format!("sponsor report build failed: {e}")))
    }

    async fn sync_sponsors_from_db(&self) -> Result<(), EngineError> {
        let rows = self.db(repo::list).await?;
        let configs: Vec<SponsorConfig> = rows.into_iter().filter_map(to_config).collect();
        let actions = {
            let mono = self.inner.sponsors.mono_ms();
            let mut rt = self.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            rt.sync_sponsors(configs, mono, now().0)
        };
        let host = self.studio_host().ok();
        apply_actions(self, host.as_ref(), actions, None).await;
        self.wake_sponsors();
        Ok(())
    }

    fn maybe_send_prelive_notice(&self) {
        if !self.inner.sponsors.prelive_notice_sent.swap(true, Ordering::AcqRel) {
            self.send_live(LiveFrame::new(
                "notice",
                &Notice::new(NoticeLevel::Info, PRE_LIVE_REMINDER).key("sponsor_disclosure"),
            ));
        }
    }
}

fn format_summary_seconds(
    seconds: &BTreeMap<String, u64>,
    dest_names: &BTreeMap<String, String>,
) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    // Insert built-in keys first so custom labels disambiguate around them deterministically.
    for (k, &v) in seconds {
        if !k.starts_with("custom:") && v > 0 {
            out.insert(k.clone(), v);
        }
    }
    for (k, &v) in seconds {
        if !k.starts_with("custom:") || v == 0 {
            continue;
        }
        let base = dest_names.get(k).map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("Custom server").to_string();
        let mut key = base.clone();
        let mut n = 2usize;
        while out.contains_key(&key) {
            key = format!("{base} ({n})");
            n += 1;
        }
        out.insert(key, v);
    }
    out
}

pub(crate) async fn run(engine: Engine) {
    loop {
        let (has_pending, is_empty) = {
            let has_pending = !engine.inner.sponsors.pending.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
            let rt = engine.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            (has_pending, rt.sponsors().is_empty() && rt.active_sponsor().is_none())
        };
        if is_empty && !has_pending && !engine.inner.sponsors.owes_writes() {
            engine.close_empty_sponsor_session_if_offline().await;
            engine.inner.sponsors.wake.notified().await;
            continue;
        }

        engine.tick_sponsors_once().await;

        let sleep_dur: Option<Duration> = {
            let has_pending = !engine.inner.sponsors.pending.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
            if has_pending {
                continue;
            }
            let mono = engine.inner.sponsors.mono_ms();
            let rt = engine.inner.sponsors.rt.lock().unwrap_or_else(|p| p.into_inner());
            if rt.sponsors().is_empty() && rt.active_sponsor().is_none() {
                None
            } else if rt.active_sponsor().is_some() {
                let dur = match rt.next_wake_mono() {
                    Some(wake_mono) => {
                        let rem = Duration::from_millis(wake_mono.saturating_sub(mono));
                        ACTIVE_POLL_INTERVAL.min(rem).max(Duration::from_millis(20))
                    }
                    None => ACTIVE_POLL_INTERVAL,
                };
                Some(dur)
            } else if !engine.inner.sponsors.was_live.load(Ordering::Acquire) && !rt.has_open_session() {
                // Offline and no active showing: park until woken by Go Live, sponsor CRUD, or manual show.
                None
            } else {
                // Live idle: park if no sponsor is scheduled; otherwise sleep until next due time.
                let has_scheduled = rt.sponsors().iter().any(SponsorConfig::is_scheduled);
                if !has_scheduled && rt.view().waiting.is_none() {
                    None
                } else {
                    Some(match rt.next_wake_mono() {
                        Some(wake_mono) => {
                            Duration::from_millis(wake_mono.saturating_sub(mono)).max(Duration::from_millis(20))
                        }
                        None => IDLE_POLL_INTERVAL,
                    })
                }
            }
        };

        let sleep_dur = if engine.inner.sponsors.owes_writes() {
            Some(sleep_dur.map_or(IDLE_POLL_INTERVAL, |d| d.min(IDLE_POLL_INTERVAL)))
        } else {
            sleep_dur
        };
        match sleep_dur {
            None => engine.inner.sponsors.wake.notified().await,
            Some(dur) => {
                tokio::select! {
                    _ = engine.inner.sponsors.wake.notified() => {}
                    _ = tokio::time::sleep(dur) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    use ferrocast_core::event::Platform;
    use ferrocast_secrets::MemorySecrets;

    use super::*;
    use crate::studio::BrbHold;
    use crate::studio_host::{OopsDone, OopsNo, StudioAct, StudioSettings, StudioStatus};

    #[derive(Debug, Default)]
    struct MockOwnStudio {
        running: AtomicBool,
        oops_cov: AtomicBool,
        layers: Mutex<Vec<Option<SponsorLayerSpec>>>,
        shots: AtomicU32,
        status_calls: AtomicU32,
        cut_ms_on_oops: AtomicU32,
        layer_active_report: Mutex<Option<bool>>,
        fail_set_layer: AtomicBool,
        discard_ms_on_stop: AtomicU32,
        shot_gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
        set_layer_gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    }

    #[async_trait::async_trait]
    impl StudioHost for MockOwnStudio {
        async fn status(&self) -> StudioStatus {
            self.status_calls.fetch_add(1, Ordering::AcqRel);
            StudioStatus {
                available: true,
                running: self.running.load(Ordering::Acquire),
                renderer: Some("ferrocast".into()),
                sponsor_layer_active: *self.layer_active_report.lock().unwrap(),
                ..Default::default()
            }
        }
        async fn start(&self) -> Result<StudioStatus, String> {
            self.running.store(true, Ordering::Release);
            Ok(self.status().await)
        }
        async fn stop(&self) -> Result<StudioStatus, String> {
            self.running.store(false, Ordering::Release);
            Ok(self.status().await)
        }
        async fn kinds(&self) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!([]))
        }
        async fn options(&self, _kind: String) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!([]))
        }
        async fn preview(&self, _rect: Option<crate::studio_host::PreviewRect>) -> Result<(), String> {
            Ok(())
        }
        async fn defaults(&self, _kind: String) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
        async fn act(&self, _act: StudioAct) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
        async fn settings(&self) -> StudioSettings {
            StudioSettings::default()
        }
        async fn set_settings(&self, _s: StudioSettings) -> Result<Option<String>, String> {
            Ok(None)
        }
        async fn stats(&self) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
        async fn record(&self, _on: bool) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
        async fn record_pause(&self, _on: bool) -> Result<(), String> {
            Ok(())
        }
        async fn monitoring(&self) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({ "devices": [] }))
        }
        async fn stream_start(
            &self,
            _server: String,
            _key: String,
            _tracks: Vec<(u32, u32, u32)>,
        ) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
        async fn stream_stop(&self) -> Result<(), String> {
            Ok(())
        }
        async fn stream_stats(&self) -> Result<serde_json::Value, String> {
            Ok(serde_json::Value::Null)
        }
        async fn obs_collections(&self) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!([]))
        }
        async fn import_obs(&self, _id: String) -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({}))
        }
        async fn discard_delay_ms(&self) -> u64 {
            self.discard_ms_on_stop.load(Ordering::Acquire) as u64
        }
        fn oops(&self) -> Result<OopsDone, OopsNo> {
            let cut_ms = self.cut_ms_on_oops.load(Ordering::Acquire);
            self.oops_cov.store(true, Ordering::Release);
            Ok(OopsDone { cut_ms, back_ms: 0 })
        }
        fn oops_covering(&self) -> bool {
            self.oops_cov.load(Ordering::Acquire)
        }
        fn clear_sponsor_layer_now(&self) {
            self.layers.lock().unwrap().push(None);
            if let Some(opt) = self.layer_active_report.lock().unwrap().as_mut() {
                *opt = false;
            }
        }
        async fn set_sponsor_layer(&self, layer: Option<SponsorLayerSpec>) -> Result<(), String> {
            let gate = self.set_layer_gate.lock().unwrap().clone();
            if layer.is_some()
                && let Some((entered, release)) = gate
            {
                entered.notify_one();
                release.notified().await;
            }
            if layer.is_some() && self.fail_set_layer.load(Ordering::Acquire) {
                return Err("mock layer failure".into());
            }
            if let Some(opt) = self.layer_active_report.lock().unwrap().as_mut() {
                *opt = layer.is_some();
            }
            self.layers.lock().unwrap().push(layer);
            Ok(())
        }
        async fn sponsor_screenshot_jpeg(&self) -> Result<Vec<u8>, String> {
            let gate = self.shot_gate.lock().unwrap().clone();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            self.shots.fetch_add(1, Ordering::AcqRel);
            Ok(b"\xff\xd8\xff\xe0shot-bytes".to_vec())
        }
    }

    fn png_bytes() -> Vec<u8> {
        vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 31,
            21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 191, 79, 227, 63, 0, 7, 138, 2, 229, 50, 95,
            22, 191, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ]
    }

    #[tokio::test]
    async fn engine_timer_paused_clock_takes_turns_captures_screenshots_and_deducts_oops() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let engine = Engine::start_with_secrets(dir.path(), secrets).await.unwrap();
        let host = Arc::new(MockOwnStudio {
            running: AtomicBool::new(true),
            cut_ms_on_oops: AtomicU32::new(6_000),
            ..Default::default()
        });
        engine.set_studio_host(host.clone());

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "First Sponsor".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "top_left".into(),
                size: "medium".into(),
                place: None,
                every_min: Some(5),
                show_s: 10,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();

        // Simulate Twitch sending cleanly + viewer count.
        *engine.inner.sponsors.test_sending_override.lock().unwrap() = Some(BTreeSet::from(["twitch".to_string()]));
        engine.state_mut().viewers.insert(Platform::Twitch, 320);

        // First tick opens live session (offline -> live) and emits S6 notice.
        let mut live_rx = engine.subscribe_live();
        engine.tick_sponsors_once().await;
        let mut saw_notice = false;
        while let Ok(f) = live_rx.try_recv() {
            if f.text.contains("sponsor_disclosure") {
                saw_notice = true;
            }
        }
        assert!(saw_notice, "S6 disclosure reminder notice must emit when going live with sponsors");

        // Advance 5 minutes (paused tokio clock): timer shows First Sponsor automatically!
        tokio::time::advance(Duration::from_secs(5 * 60)).await;
        engine.tick_sponsors_once().await;
        assert_eq!(engine.sponsors_state().showing.as_ref().map(|s| s.id.as_str()), Some(s1.id.as_str()));

        // Advance 1s -> screenshot captured + 1s counted, then 9 more seconds -> 10s shown!
        tokio::time::advance(Duration::from_secs(1)).await;
        engine.tick_sponsors_once().await;
        assert_eq!(host.shots.load(Ordering::Acquire), 1);

        tokio::time::advance(Duration::from_secs(9)).await;
        engine.tick_sponsors_once().await;
        assert!(engine.sponsors_state().showing.is_none());

        let reports = engine.sponsor_reports().await.unwrap();
        assert_eq!(reports[0].seconds.get("twitch").copied(), Some(10));

        // Oops cuts 6 seconds! 10s -> 4s remaining.
        let done = engine.studio_oops().unwrap();
        assert_eq!(done.cut_ms, 6_000);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let reports_after = engine.sponsor_reports().await.unwrap();
        assert_eq!(reports_after[0].seconds.get("twitch").copied(), Some(4));

        // BRB pauses timer cleanly when due again.
        host.oops_cov.store(false, Ordering::Release);
        engine.studio().brb_holds.lock().unwrap().insert(BrbHold::Manual);
        tokio::time::advance(Duration::from_secs(5 * 60)).await;
        engine.tick_sponsors_once().await;
        assert!(engine.sponsors_state().showing.is_none());
        assert_eq!(engine.sponsors_state().waiting, Some(crate::sponsor_counter::WaitingReason::Brb));
    }

    fn custom_dest(id: &str, name: &str, canvas: crate::golive::Canvas) -> crate::golive::DestinationConfig {
        crate::golive::DestinationConfig {
            id: id.into(),
            kind: ferrocast_golive::probe::Service::Custom,
            name: Some(name.into()),
            url: Some("rtmp://127.0.0.1:19999/app".into()),
            enabled: true,
            canvas,
            light: false,
            enhanced: false,
            brand: None,
            quality: crate::golive::DestinationQuality::SameAsMain,
        }
    }

    #[tokio::test]
    async fn vertical_destinations_and_vertical_groups_never_count_and_platform_counts_once_by_main() {
        use crate::golive::{Canvas, EncodeKey, GROUP_MAIN, GROUP_VERTICAL, YOUTUBE_VERTICAL};
        use crate::studio_host::EncodeGroupSpec;
        use ferrocast_golive::flv::VideoCodec;

        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let engine = Engine::start_with_secrets(dir.path(), secrets).await.unwrap();
        let host = Arc::new(MockOwnStudio { running: AtomicBool::new(true), ..Default::default() });
        engine.set_studio_host(host.clone());

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Vertical Filter Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "top_left".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 10,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();

        let mut cfg = engine.golive_config();
        for d in &mut cfg.destinations {
            d.enabled = d.id == "youtube" || d.id == YOUTUBE_VERTICAL;
        }
        // Custom vertical server misleadingly named "Twitch", plus a custom main server misleadingly named "YouTube".
        cfg.destinations.push(custom_dest("c_vert_tw", "Twitch", Canvas::Vertical));
        cfg.destinations.push(custom_dest("c_main_yt", "YouTube", Canvas::Main));
        engine.save_golive(cfg).await.unwrap();

        engine.set_studio_live(true);
        engine.set_active_group_for_test(EncodeGroupSpec {
            id: GROUP_MAIN.into(),
            key: EncodeKey {
                canvas: Canvas::Main,
                width: 1920,
                height: 1080,
                fps: 30,
                fps_ntsc: false,
                kbps: 6000,
                codec: VideoCodec::H264,
                keyframe_s: 2,
                strict_cbr: false,
                no_bframes: false,
                audio_kbps: 160,
            },
            extra_tracks: Vec::new(),
            vod_track: false,
            is_light: false,
            is_twitch_eb: false,
            cap_kbps: None,
            cap_size: None,
        });
        engine.set_active_group_for_test(EncodeGroupSpec {
            id: GROUP_VERTICAL.into(),
            key: EncodeKey {
                canvas: Canvas::Vertical,
                width: 1080,
                height: 1920,
                fps: 30,
                fps_ntsc: false,
                kbps: 4500,
                codec: VideoCodec::H264,
                keyframe_s: 2,
                strict_cbr: false,
                no_bframes: false,
                audio_kbps: 160,
            },
            extra_tracks: Vec::new(),
            vod_track: false,
            is_light: false,
            is_twitch_eb: false,
            cap_kbps: None,
            cap_size: None,
        });

        engine.state_mut().viewers.insert(Platform::Youtube, 500);
        engine.state_mut().viewers.insert(Platform::Twitch, 250);

        // 1) ONLY vertical destinations live -> nothing counts!
        let _yt_vert_tx = engine.replace_running_health_for_test(YOUTUBE_VERTICAL, GROUP_VERTICAL, 4500, 10_000);
        let _c_vert_tx = engine.replace_running_health_for_test("c_vert_tw", GROUP_VERTICAL, 4500, 10_000);
        assert!(collect_sending_platforms(&engine).is_empty(), "vertical destinations alone must not count");
        engine.tick_sponsors_once().await;
        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        engine.tick_sponsors_once().await;
        assert!(engine.sponsor_reports().await.unwrap().is_empty());

        // 2) YouTube main + YouTube vertical both live -> "youtube" counted ONCE by main; custom main named "YouTube"
        // must NOT count as "youtube" or inherit YouTube's viewer count.
        let _yt_main_tx = engine.replace_running_health_for_test("youtube", GROUP_MAIN, 6000, 10_000);
        let _c_main_tx = engine.replace_running_health_for_test("c_main_yt", GROUP_MAIN, 6000, 10_000);
        let sending = collect_sending_platforms(&engine);
        assert!(sending.contains("youtube"));
        assert!(!sending.contains("twitch"), "vertical custom named Twitch must not count");
        assert!(!sending.contains("YouTube"), "must use destination key, not display name");

        engine.tick_sponsors_once().await;
        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        engine.tick_sponsors_once().await;

        let reports = engine.sponsor_reports().await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].shown, 1);
        assert_eq!(reports[0].seconds.get("youtube").copied(), Some(10));
        assert_eq!(reports[0].seconds.get("twitch").copied(), None);
        let (_, html) = engine.sponsor_report_html(&reports[0].session_id, &s1.id).await.unwrap();
        assert!(html.contains("500"), "YouTube main viewer count recorded");
        assert!(!html.contains("250"), "vertical Twitch viewer count must never appear");
    }

    #[tokio::test]
    async fn obs_fed_while_studio_runs_and_inactive_backup_never_count() {
        use crate::golive::{Canvas, DestAdvanced, EncodeKey, GROUP_MAIN};
        use crate::studio_host::EncodeGroupSpec;
        use ferrocast_golive::flv::VideoCodec;

        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let engine = Engine::start_with_secrets(dir.path(), secrets).await.unwrap();
        // Studio happens to be open & running, NOT streaming!
        let host = Arc::new(MockOwnStudio { running: AtomicBool::new(true), ..Default::default() });
        engine.set_studio_host(host.clone());

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Studio Gate Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "top_left".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 10,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();

        let mut cfg = engine.golive_config();
        for d in &mut cfg.destinations {
            d.enabled = d.id == "twitch" || d.id == "kick";
        }
        let mut prim = custom_dest("c_prim", "Primary", Canvas::Main);
        prim.brand = Some("facebook".into());
        let mut back = custom_dest("c_back", "Backup", Canvas::Main);
        back.brand = Some("x".into());
        cfg.destinations.push(prim);
        cfg.destinations.push(back);
        cfg.advanced.per.insert("c_prim".into(), DestAdvanced { backup: Some("c_back".into()), ..Default::default() });
        engine.save_golive(cfg).await.unwrap();

        // Part A: OBS feeds Twitch while Studio happens to run (studio_live == false) -> never count!
        engine.set_studio_live(false);
        let tw_tx = engine.replace_running_health_for_test("twitch", GROUP_MAIN, 6000, 10_000);
        assert!(collect_sending_platforms(&engine).is_empty(), "OBS-fed stream must not count while Studio runs");
        engine.tick_sponsors_once().await;
        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        engine.tick_sponsors_once().await;
        assert!(engine.sponsor_reports().await.unwrap().is_empty());

        // Part B: Studio is live in encode-group mode on a custom group for Kick; GROUP_MAIN is NOT in active_groups
        // (e.g. fed externally by OBS) -> only Kick counts, not Twitch on GROUP_MAIN.
        engine.set_studio_live(true);
        let kick_gid = "g_1280x720_30_3500_h264_test".to_string();
        engine.set_active_group_for_test(EncodeGroupSpec {
            id: kick_gid.clone(),
            key: EncodeKey {
                canvas: Canvas::Main,
                width: 1280,
                height: 720,
                fps: 30,
                fps_ntsc: false,
                kbps: 3500,
                codec: VideoCodec::H264,
                keyframe_s: 2,
                strict_cbr: false,
                no_bframes: false,
                audio_kbps: 160,
            },
            extra_tracks: Vec::new(),
            vod_track: false,
            is_light: false,
            is_twitch_eb: false,
            cap_kbps: None,
            cap_size: None,
        });
        let kick_tx = engine.replace_running_health_for_test("kick", &kick_gid, 3500, 10_000);
        let sending_groups = collect_sending_platforms(&engine);
        assert_eq!(sending_groups, BTreeSet::from(["kick".to_string()]));

        // Part C: Standby backup c_back must NOT count while primary c_prim is healthy; counts ONLY when c_prim
        // is failing & not Live.
        let main_spec = EncodeGroupSpec {
            id: GROUP_MAIN.into(),
            key: EncodeKey {
                canvas: Canvas::Main,
                width: 1920,
                height: 1080,
                fps: 30,
                fps_ntsc: false,
                kbps: 6000,
                codec: VideoCodec::H264,
                keyframe_s: 2,
                strict_cbr: false,
                no_bframes: false,
                audio_kbps: 160,
            },
            extra_tracks: Vec::new(),
            vod_track: false,
            is_light: false,
            is_twitch_eb: false,
            cap_kbps: None,
            cap_size: None,
        };
        engine.set_active_group_for_test(main_spec);
        let prim_tx = engine.replace_running_health_for_test("c_prim", GROUP_MAIN, 6000, 10_000);
        let back_tx = engine.replace_running_health_for_test("c_back", GROUP_MAIN, 6000, 10_000);

        let sending_standby = collect_sending_platforms(&engine);
        assert!(sending_standby.contains("facebook"), "primary on air must count");
        assert!(!sending_standby.contains("x"), "standby backup not on air must never count");

        // Primary fails and backup takes over (failing=true, primary not Live) -> backup counts!
        prim_tx.send_modify(|h| {
            h.state = ferrocast_golive::PushState::Reconnecting { attempt: 1, retry_in_ms: 1000, reason: "net".into() }
        });
        engine.seed_backup_failing_for_test("c_prim", true);
        let sending_failover = collect_sending_platforms(&engine);
        assert!(!sending_failover.contains("facebook"), "reconnecting primary must not count");
        assert!(sending_failover.contains("x"), "active failover backup on air must count");

        // Only the backup is up and it is reconnecting: the stream still runs, also when the
        // backup itself is switched off (it stands in for the primary).
        for tx in [&prim_tx, &tw_tx, &kick_tx] {
            tx.send_modify(|h| {
                h.state = ferrocast_golive::PushState::Failed {
                    reason: "net".into(),
                    detail: None,
                    attempts: 3,
                    refused: false,
                }
            });
        }
        back_tx.send_modify(|h| {
            h.state = ferrocast_golive::PushState::Reconnecting { attempt: 1, retry_in_ms: 1000, reason: "net".into() }
        });
        let mut cfg = engine.golive_config();
        cfg.destinations.iter_mut().find(|d| d.id == "c_back").unwrap().enabled = false;
        engine.save_golive(cfg).await.unwrap();
        engine.seed_backup_failing_for_test("c_prim", true);
        assert!(engine.golive_studio_main_session_live(), "a reconnecting stand-in keeps the stream open");
        back_tx.send_modify(|h| h.state = ferrocast_golive::PushState::Live);

        // The primary is back while the backup still sends (until BACKUP_AFTER): both platforms show the picture.
        prim_tx.send_modify(|h| h.state = ferrocast_golive::PushState::Live);
        let sending_failback = collect_sending_platforms(&engine);
        assert!(sending_failback.contains("facebook"));
        assert!(sending_failback.contains("x"), "a backup that still sends still shows the sponsor");
        engine.seed_backup_failing_for_test("c_prim", false);
        assert!(!collect_sending_platforms(&engine).contains("x"), "a backup that stepped back doesn't count");
    }

    #[tokio::test]
    async fn oops_delay_partly_inside_cut_keeps_uncut_seconds_viewers_and_finalized_end_time() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let engine = Engine::start_with_secrets(dir.path(), secrets).await.unwrap();
        // 15s Oops delay: viewers receive frames 15s after Studio draws them.
        let host = Arc::new(MockOwnStudio {
            running: AtomicBool::new(true),
            cut_ms_on_oops: AtomicU32::new(15_000),
            ..Default::default()
        });
        engine.set_studio_host(host.clone());

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Delay Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "bottom_right".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 10,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();

        *engine.inner.sponsors.test_sending_override.lock().unwrap() = Some(BTreeSet::from(["twitch".to_string()]));
        engine.state_mut().viewers.insert(Platform::Twitch, 300);
        engine.tick_sponsors_once().await;

        // Show s1 for 10s: first 4s at 300 viewers, next 6s at 600 viewers.
        engine.sponsor_show(&s1.id).await.unwrap();
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(1)).await;
            engine.tick_sponsors_once().await;
        }
        engine.state_mut().viewers.insert(Platform::Twitch, 600);
        for _ in 0..6 {
            tokio::time::advance(Duration::from_secs(1)).await;
            engine.tick_sponsors_once().await;
        }
        assert!(engine.sponsors_state().showing.is_none());

        // 9s pass after showing finished: with a 15s Oops delay, viewers have seen the first 4s and
        // the remaining 6s of the showing (plus 9s after it) are still in the delay buffer.
        tokio::time::advance(Duration::from_secs(9)).await;
        engine.tick_sponsors_once().await;

        let done = engine.studio_oops().unwrap();
        assert_eq!(done.cut_ms, 15_000);

        let reports = engine.sponsor_reports().await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].shown, 1);
        assert_eq!(reports[0].seconds.get("twitch").copied(), Some(4));

        let (_, html) = engine.sponsor_report_html(&reports[0].session_id, &s1.id).await.unwrap();
        assert!(!html.contains("Interrupted"), "finalized showing partly cut by Oops must keep its end time");
        assert!(html.contains("<td>4 s</td>"), "HTML report must keep only the 4 uncut seconds");
        assert!(html.contains("300 viewers on average"), "viewer average must exclude the cut 6s slice");
    }

    #[tokio::test]
    async fn empty_sponsor_list_sleeps_until_woken_no_polling_no_queue_lock_no_status() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let engine = Engine::start_with_secrets(dir.path(), secrets).await.unwrap();
        let host = Arc::new(MockOwnStudio { running: AtomicBool::new(true), ..Default::default() });
        engine.set_studio_host(host.clone());

        // Hold the alert queue lock: an empty sponsor list must not lock it or call Studio status.
        let queue_guard = engine.inner.queue.lock().await;
        for _ in 0..12 {
            tokio::time::advance(Duration::from_secs(10)).await;
            tokio::task::yield_now().await;
        }
        tokio::time::timeout(Duration::from_millis(50), engine.tick_sponsors_once())
            .await
            .expect("empty sponsor tick must not block on alert queue lock");
        drop(queue_guard);
        tokio::task::yield_now().await;

        assert_eq!(host.status_calls.load(Ordering::Acquire), 0, "empty list must make zero Studio status calls");

        // Adding a sponsor wakes the loop and resumes status/polling.
        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Woken Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "top_left".into(),
                size: "medium".into(),
                place: None,
                every_min: Some(5),
                show_s: 10,
                enabled: true,
            })
            .await
            .unwrap();
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(host.status_calls.load(Ordering::Acquire) > 0, "creating a sponsor must wake the loop");

        // Deleting the last sponsor puts the loop back to sleep with zero further polling/status calls.
        engine.sponsor_delete(&s1.id).await.unwrap();
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        let calls_after_delete = host.status_calls.load(Ordering::Acquire);
        for _ in 0..12 {
            tokio::time::advance(Duration::from_secs(10)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(
            host.status_calls.load(Ordering::Acquire),
            calls_after_delete,
            "returning to empty list must stop polling and Studio status calls"
        );
    }

    #[tokio::test]
    async fn privacy_oops_while_screenshot_in_flight_erases_screenshot_and_report_hides_it() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_secrets(dir.path(), Arc::new(MemorySecrets::default())).await.unwrap();
        let host = Arc::new(MockOwnStudio {
            running: AtomicBool::new(true),
            cut_ms_on_oops: AtomicU32::new(30_000),
            ..Default::default()
        });
        engine.set_studio_host(host.clone());

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Privacy Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "bottom_right".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 20,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();
        *engine.inner.sponsors.test_sending_override.lock().unwrap() = Some(BTreeSet::from(["twitch".to_string()]));
        engine.tick_sponsors_once().await;

        // First: showing 1 runs 5s with a saved screenshot, then Oops cuts 3s keeping 2s -> report must keep 2s & DROP screenshot.
        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        engine.tick_sponsors_once().await;
        assert_eq!(host.shots.load(Ordering::Acquire), 1);
        tokio::time::advance(Duration::from_secs(4)).await;
        engine.tick_sponsors_once().await;
        engine.sponsor_hide().await.unwrap();
        // Partial Oops cuts last 3s of that 5s showing -> 2s kept, screenshot physically scrubbed!
        host.cut_ms_on_oops.store(3_000, Ordering::Release);
        engine.studio_oops().unwrap();
        let reports_partial = engine.sponsor_reports().await.unwrap();
        assert_eq!(reports_partial.len(), 1);
        assert_eq!(reports_partial[0].seconds.get("twitch").copied(), Some(2));
        let (_, html_partial) = engine.sponsor_report_html(&reports_partial[0].session_id, &s1.id).await.unwrap();
        assert!(
            !html_partial.contains("data:image/jpeg;base64,"),
            "partial Oops cut with remaining seconds must strip screenshot"
        );

        // Advance 35s past Showing #1 before Showing #2 so Showing #1 remains outside the 30s Oops cut.
        tokio::time::advance(Duration::from_secs(35)).await;
        engine.tick_sponsors_once().await;

        // Second: arm capture gate & Oops 30s while a new screenshot capture is suspended mid-flight.
        host.oops_cov.store(false, Ordering::Release);
        host.cut_ms_on_oops.store(30_000, Ordering::Release);
        let shot_entered = Arc::new(tokio::sync::Notify::new());
        let shot_release = Arc::new(tokio::sync::Notify::new());
        *host.shot_gate.lock().unwrap() = Some((shot_entered.clone(), shot_release.clone()));

        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_millis(600)).await;

        let eng_tick = engine.clone();
        let tick_fut = tokio::spawn(async move { eng_tick.tick_sponsors_once().await });
        shot_entered.notified().await;

        // While screenshot capture is in flight, streamer presses Oops!
        engine.studio_oops().unwrap();
        assert!(host.layers.lock().unwrap().last().is_some_and(Option::is_none), "Oops must hide layer immediately");
        shot_release.notify_one();
        tick_fut.await.unwrap();

        let reports = engine.sponsor_reports().await.unwrap();
        assert_eq!(reports.len(), 1);
        let (_, html) = engine.sponsor_report_html(&reports[0].session_id, &s1.id).await.unwrap();
        assert!(
            !html.contains("data:image/jpeg;base64,"),
            "screenshot captured in flight during Oops must never appear in report"
        );
        let shot_count: i64 = engine
            .db(|s| {
                s.read(|c| {
                    c.query_row("SELECT COUNT(*) FROM sponsor_showing_screenshots", [], |r| r.get(0))
                        .map_err(Into::into)
                })
            })
            .await
            .unwrap();
        assert_eq!(shot_count, 0, "no screenshot bytes may remain in SQLite after partial or in-flight Oops cuts");
    }

    /// The database refuses to remove the picture Oops took back (a full disk, say): no report
    /// is given out until it is gone, and it goes as soon as the database works again.
    #[tokio::test]
    async fn a_picture_oops_could_not_remove_is_never_reported_and_goes_later() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_secrets(dir.path(), Arc::new(MemorySecrets::default())).await.unwrap();
        let host = Arc::new(MockOwnStudio {
            running: AtomicBool::new(true),
            cut_ms_on_oops: AtomicU32::new(3_000),
            ..Default::default()
        });
        engine.set_studio_host(host.clone());
        let input = serde_json::json!({ "name": "Brand", "show_s": 20 });
        let s1 = engine.sponsor_create(serde_json::from_value(input).unwrap()).await.unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();
        *engine.inner.sponsors.test_sending_override.lock().unwrap() = Some(BTreeSet::from(["twitch".to_string()]));
        engine.tick_sponsors_once().await;
        engine.sponsor_show(&s1.id).await.unwrap();
        for secs in [1, 4] {
            tokio::time::advance(Duration::from_secs(secs)).await;
            engine.tick_sponsors_once().await;
        }
        assert_eq!(host.shots.load(Ordering::Acquire), 1);
        let session = engine.sponsor_reports().await.unwrap()[0].session_id.clone();
        let sql = |q: &'static str| engine.db(move |s| s.write(|tx| tx.execute_batch(q).map_err(Into::into)));

        sql("CREATE TRIGGER stuck BEFORE DELETE ON sponsor_showing_screenshots BEGIN SELECT RAISE(ABORT, 'x'); END")
            .await
            .unwrap();
        engine.studio_oops().unwrap();
        assert!(engine.sponsor_report_html(&session, &s1.id).await.is_err(), "the picture is still there: no report");

        sql("DROP TRIGGER stuck").await.unwrap();
        engine.tick_sponsors_once().await;
        let left = engine
            .db(|s| {
                s.read(|c| {
                    c.query_row("SELECT COUNT(*) FROM sponsor_showing_screenshots", [], |r| r.get::<_, i64>(0))
                        .map_err(Into::into)
                })
            })
            .await
            .unwrap();
        assert_eq!(left, 0, "the next look removes it");
        let (_, html) = engine.sponsor_report_html(&session, &s1.id).await.unwrap();
        assert!(!html.contains("data:image/jpeg;base64,"));
    }

    #[tokio::test]
    async fn race_oops_during_sponsor_show_never_leaves_sponsor_on_air() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_secrets(dir.path(), Arc::new(MemorySecrets::default())).await.unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let host = Arc::new(MockOwnStudio {
            running: AtomicBool::new(true),
            cut_ms_on_oops: AtomicU32::new(15_000),
            set_layer_gate: Mutex::new(Some((entered.clone(), release.clone()))),
            ..Default::default()
        });
        engine.set_studio_host(host.clone());

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Race Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "bottom_right".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 15,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();

        let eng_show = engine.clone();
        let id = s1.id.clone();
        let show_task = tokio::spawn(async move { eng_show.sponsor_show(&id).await });
        entered.notified().await;

        engine.studio_oops().unwrap();
        release.notify_one();
        let res = show_task.await.unwrap();
        assert!(res.is_err(), "sponsor_show overlapping Oops must be refused");
        assert!(engine.sponsors_state().showing.is_none(), "sponsor_state must have no active showing");
        assert!(
            host.layers.lock().unwrap().last().is_some_and(Option::is_none),
            "Studio layer must stay cleared after Oops"
        );
    }

    #[tokio::test]
    async fn brief_reconnect_discard_delay_custom_dest_and_manual_idle_checks() {
        use crate::golive::Canvas;
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_secrets(dir.path(), Arc::new(MemorySecrets::default())).await.unwrap();
        let host = Arc::new(MockOwnStudio {
            running: AtomicBool::new(true),
            discard_ms_on_stop: AtomicU32::new(10_000),
            ..Default::default()
        });
        engine.set_studio_host(host.clone());

        let mut cfg = engine.golive_config();
        for d in &mut cfg.destinations {
            d.enabled = d.id == "twitch";
        }
        let custom = custom_dest("c_my_rtmp", "My OwnCast Server", Canvas::Main);
        cfg.destinations.push(custom);
        engine.save_golive(cfg).await.unwrap();
        engine.set_studio_live(true);
        let tw_tx = engine.replace_running_health_for_test("twitch", crate::golive::GROUP_MAIN, 6000, 10_000);
        let custom_tx = engine.replace_running_health_for_test("c_my_rtmp", crate::golive::GROUP_MAIN, 6000, 10_000);

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Manual Only".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "bottom_right".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 20,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();
        engine.tick_sponsors_once().await;

        // Manual showing starts -> runs 20s -> both Twitch & custom appear, custom under streamer's own name.
        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_secs(20)).await;
        engine.tick_sponsors_once().await;

        let rep_before = engine.sponsor_reports().await.unwrap();
        assert_eq!(rep_before.len(), 1);
        let orig_session = rep_before[0].session_id.clone();
        assert!(
            rep_before[0].seconds.contains_key("My OwnCast Server"),
            "report summary must show streamer's custom name, got {:?}",
            rep_before[0].seconds
        );
        assert!(
            !rep_before[0].seconds.keys().any(|k| k.starts_with("custom:")),
            "raw custom:<id> leaked into summary: {:?}",
            rep_before[0].seconds
        );
        let (_, html_before) = engine.sponsor_report_html(&orig_session, &s1.id).await.unwrap();
        assert!(html_before.contains("My OwnCast Server"));
        assert!(!html_before.contains("custom:c_my_rtmp"));

        // Brief single-platform reconnect: zero sending platforms while twitch is Reconnecting and studio stays live.
        custom_tx.send_modify(|h| {
            h.state = ferrocast_golive::PushState::Reconnecting { attempt: 1, retry_in_ms: 1000, reason: "net".into() };
        });
        tw_tx.send_modify(|h| {
            h.state = ferrocast_golive::PushState::Reconnecting { attempt: 1, retry_in_ms: 1000, reason: "net".into() };
        });
        assert!(engine.golive_studio_main_sending_platforms().is_empty());
        engine.tick_sponsors_once().await;
        assert!(
            engine.inner.sponsors.rt.lock().unwrap().has_open_session(),
            "brief reconnect must keep same session open"
        );

        tw_tx.send_modify(|h| h.state = ferrocast_golive::PushState::Live);
        custom_tx.send_modify(|h| h.state = ferrocast_golive::PushState::Live);
        engine.tick_sponsors_once().await;

        // Finding 12: manual-only idle live stream must not poll Studio status at 4 Hz!
        let before_idle_calls = host.status_calls.load(Ordering::Acquire);
        for _ in 0..20 {
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        let after_idle_calls = host.status_calls.load(Ordering::Acquire);
        assert!(
            after_idle_calls - before_idle_calls <= 2,
            "manual-only live stream must not poll at 4Hz (made {} status calls in 20s)",
            after_idle_calls - before_idle_calls
        );

        // Show 10s, then stop stream with discard_delay = true -> cuts those 10s!
        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        engine.tick_sponsors_once().await;
        engine.studio_stream_stop(true).await.unwrap();
        let rep_after = engine.sponsor_reports().await.unwrap();
        assert_eq!(rep_after.len(), 1, "reconnect must keep 1 report total, got {}", rep_after.len());
        assert_eq!(rep_after[0].session_id, orig_session);
        assert_eq!(rep_after[0].seconds.get("twitch").copied(), Some(20), "10s discarded delay stop must cut last 10s");
    }

    #[tokio::test]
    async fn collection_switch_reapplies_layer_and_failed_load_clears_active_showing() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_secrets(dir.path(), Arc::new(MemorySecrets::default())).await.unwrap();
        let host = Arc::new(MockOwnStudio {
            running: AtomicBool::new(true),
            layer_active_report: Mutex::new(Some(true)),
            ..Default::default()
        });
        engine.set_studio_host(host.clone());
        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Switch Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "bottom_right".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 30,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();
        *engine.inner.sponsors.test_sending_override.lock().unwrap() = Some(BTreeSet::from(["twitch".to_string()]));
        engine.tick_sponsors_once().await;

        engine.sponsor_show(&s1.id).await.unwrap();
        // Simulate Studio collection switch wiping Stage's sponsor_overlay while showing is active:
        *host.layer_active_report.lock().unwrap() = Some(false);
        tokio::time::advance(Duration::from_secs(1)).await;
        engine.tick_sponsors_once().await;
        assert_eq!(
            *host.layer_active_report.lock().unwrap(),
            Some(true),
            "lost layer after collection switch must be re-applied"
        );
        assert!(
            engine.inner.sponsors.rt.lock().unwrap().current_session_snapshots().is_empty(),
            "invisible tick before re-apply must not count"
        );
        // After re-apply, the next visible second counts normally:
        tokio::time::advance(Duration::from_secs(1)).await;
        engine.tick_sponsors_once().await;
        assert_eq!(engine.sponsor_reports().await.unwrap()[0].seconds.get("twitch").copied(), Some(1));

        // Now force set_sponsor_layer error and lose layer -> re-apply fails and clears active_showing cleanly.
        host.fail_set_layer.store(true, Ordering::Release);
        *host.layer_active_report.lock().unwrap() = Some(false);
        tokio::time::advance(Duration::from_secs(1)).await;
        engine.tick_sponsors_once().await;
        assert!(engine.sponsors_state().showing.is_none(), "failed layer apply must clear stuck active_showing");
    }

    #[tokio::test]
    async fn stale_viewer_count_after_platform_failure_is_ignored_until_fresh_count_arrives() {
        tokio::time::pause();
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_secrets(dir.path(), Arc::new(MemorySecrets::default())).await.unwrap();
        let host = Arc::new(MockOwnStudio { running: AtomicBool::new(true), ..Default::default() });
        engine.set_studio_host(host);
        let mut cfg = engine.golive_config();
        for d in &mut cfg.destinations {
            d.enabled = d.id == "twitch";
        }
        engine.save_golive(cfg).await.unwrap();
        engine.set_studio_live(true);
        let tw_tx = engine.replace_running_health_for_test("twitch", crate::golive::GROUP_MAIN, 6000, 10_000);
        // Connector leaves st.live[Twitch] = true temporarily while st.viewers = 400 (stale EventSub lag):
        {
            let mut st = engine.state_mut();
            st.live.insert(Platform::Twitch, true);
            st.viewers.insert(Platform::Twitch, 437);
        }

        let s1 = engine
            .sponsor_create(SponsorInput {
                name: "Viewer Fresh Brand".into(),
                label: "ad".into(),
                language: Some("en".into()),
                position: "bottom_right".into(),
                size: "medium".into(),
                place: None,
                every_min: None,
                show_s: 30,
                enabled: true,
            })
            .await
            .unwrap();
        engine.sponsor_save_image(&s1.id, Some("image/png"), png_bytes()).await.unwrap();
        engine.tick_sponsors_once().await;

        // Twitch fails -> stops in GoLive (`PushState::Failed`):
        tw_tx.send_modify(|h| {
            h.state = ferrocast_golive::PushState::Failed {
                reason: "drop".into(),
                detail: None,
                attempts: 3,
                refused: false,
            };
        });
        engine.tick_sponsors_once().await;

        // Twitch recovers to Live BEFORE any fresh ViewerCount arrives -> stale 437 must be ignored!
        tw_tx.send_modify(|h| h.state = ferrocast_golive::PushState::Live);
        engine.sponsor_show(&s1.id).await.unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
        engine.tick_sponsors_once().await;
        let rep = engine.sponsor_reports().await.unwrap();
        assert_eq!(rep.len(), 1);
        let (_, html_stale) = engine.sponsor_report_html(&rep[0].session_id, &s1.id).await.unwrap();
        assert!(!html_stale.contains("437"), "old pre-failure viewer count 437 must not pollute report");

        // Fresh ViewerCount (263) arrives -> recorded normally on subsequent ticks!
        {
            engine.state_mut().viewers.insert(Platform::Twitch, 263);
            engine.bump_viewer_fresh(Platform::Twitch);
        }
        tokio::time::advance(Duration::from_secs(5)).await;
        engine.tick_sponsors_once().await;
        let rep2 = engine.sponsor_reports().await.unwrap();
        let (_, html_fresh) = engine.sponsor_report_html(&rep2[0].session_id, &s1.id).await.unwrap();
        assert!(html_fresh.contains("263"), "fresh viewer count 263 after recovery must appear");
    }
}
