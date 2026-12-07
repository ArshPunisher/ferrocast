//! Channel totals for the Counter widget: how many followers and paid subscribers each
//! connected channel has (API.md `GET /channel-totals`).
//!
//! Each platform is asked through its own connector (`Connector::channel_total`): Twitch followers
//! and subscribers, YouTube subscribers, Kick subscribers. Kick has no follower total, so Ferrocast
//! counts the follows it sees (`since_connected`). The last numbers are kept in the store, so a
//! counter shows a number straight after the app starts, and a live follow or subscription moves
//! its number between two polls.
//!
//! Poll rates (YouTube's daily quota is small): YouTube every 5 min live and 15 min offline,
//! Twitch and Kick every 60 s live and 5 min offline, a total the platform doesn't give (hidden,
//! Affiliate only) every 15 min. Errors back off, a platform that isn't connected isn't asked.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferrocast_connector::{Connector, ConnectorError};
use ferrocast_core::event::{Event, EventKind, Origin, Platform};
use ferrocast_core::overlay::WidgetKind;
use ferrocast_core::totals::{ChannelTotal, TOTAL_PLATFORMS, TotalMetric, TotalReading, TotalStatus, has_total};
use ferrocast_store::repo;
use serde_json::json;
use tokio::sync::Notify;

use crate::frames::{Audience, OverlayFrame};
use crate::viewers::{Clock, TokioClock, live_snapshot};
use crate::{Engine, now, platform_key};

/// What is polled: every (platform, total) a platform gives out. Kick's followers are counted
/// from events instead.
const SLOTS: [(Platform, TotalMetric); 4] = [
    (Platform::Twitch, TotalMetric::Followers),
    (Platform::Twitch, TotalMetric::PaidSubs),
    (Platform::Youtube, TotalMetric::Followers),
    (Platform::Kick, TotalMetric::PaidSubs),
];

const INITIAL_DELAY: Duration = Duration::from_secs(3);
const POLL_TWITCH_LIVE: Duration = Duration::from_secs(60);
const POLL_TWITCH_OFFLINE: Duration = Duration::from_secs(300);
const POLL_YOUTUBE_LIVE: Duration = Duration::from_secs(300);
const POLL_YOUTUBE_OFFLINE: Duration = Duration::from_secs(900);
/// A total the platform doesn't give (hidden, Affiliate only): look again now and then.
const POLL_SLOW: Duration = Duration::from_secs(900);
const MAX_BACKOFF: Duration = Duration::from_secs(900);
const AUTH_BACKOFF: Duration = Duration::from_secs(900);
/// A total whose save failed is saved again this often.
const SAVE_RETRY: Duration = Duration::from_secs(30);

fn platform_index(p: Platform) -> Option<usize> {
    TOTAL_PLATFORMS.iter().position(|x| *x == p)
}

fn interval(platform: Platform, live: bool, slow: bool) -> Duration {
    match (platform, live, slow) {
        (_, _, true) => POLL_SLOW,
        (Platform::Youtube, true, _) => POLL_YOUTUBE_LIVE,
        (Platform::Youtube, false, _) => POLL_YOUTUBE_OFFLINE,
        (_, true, _) => POLL_TWITCH_LIVE,
        (_, false, _) => POLL_TWITCH_OFFLINE,
    }
}

fn backoff(platform: Platform, failures: u32) -> Duration {
    interval(platform, true, false).saturating_mul(1u32 << failures.min(4)).min(MAX_BACKOFF)
}

/// Whether Ferrocast counts this total from events instead of asking the platform.
fn counted_by_events(platform: Platform, metric: TotalMetric) -> bool {
    platform == Platform::Kick && metric == TotalMetric::Followers
}

#[derive(Debug, Default, Clone)]
struct Slot {
    next: Option<Instant>,
    last: Option<Instant>,
    failures: u32,
    /// The platform last said "hidden" or "not for this channel".
    slow: bool,
    warned: bool,
}

/// The connector of each platform, as the schedule last saw it.
pub(crate) type Conns = [Option<Arc<dyn Connector>>; 3];

/// When each total is asked for next.
#[derive(Debug, Default)]
pub(crate) struct Schedule {
    slots: [Slot; 4],
    /// Which connector each platform's slots were scheduled for: a different one (another account
    /// signed in) starts over, instead of inheriting the old account's backoff.
    conns: Conns,
}

/// What one poll came to.
#[derive(Debug)]
pub(crate) enum Outcome<'a> {
    /// A number.
    Count,
    /// Hidden, unavailable or not given at all: asked again slowly.
    Slow,
    Failed(&'a ConnectorError),
}

impl Schedule {
    pub(crate) fn sync(&mut self, live: [bool; 3], conns: &Conns, now: Instant) {
        for (pi, conn) in conns.iter().enumerate() {
            let same = match (&self.conns[pi], conn) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if !same {
                // A replacement (or a first) connector is asked after the short first wait; its
                // predecessor's failures and backoff say nothing about it.
                self.conns[pi] = conn.clone();
                for (i, (p, _)) in SLOTS.iter().enumerate() {
                    if platform_index(*p) == Some(pi) {
                        self.slots[i] = Slot::default();
                    }
                }
            }
        }
        for (i, (p, _)) in SLOTS.iter().enumerate() {
            let Some(pi) = platform_index(*p) else { continue };
            let slot = &mut self.slots[i];
            if conns[pi].is_none() {
                *slot = Slot::default();
                continue;
            }
            match slot.last {
                None if slot.next.is_none() => slot.next = Some(now + INITIAL_DELAY),
                // A stream starting or ending changes how often it is asked.
                Some(last) if slot.failures == 0 => slot.next = Some(last + interval(*p, live[pi], slot.slow)),
                _ => {}
            }
        }
    }

    pub(crate) fn due(&self, now: Instant) -> [bool; 4] {
        std::array::from_fn(|i| self.slots[i].next.is_some_and(|t| t <= now))
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.slots.iter().filter_map(|s| s.next).min()
    }

    pub(crate) fn record(&mut self, idx: usize, outcome: &Outcome<'_>, live: bool, now: Instant) {
        let platform = SLOTS[idx].0;
        let slot = &mut self.slots[idx];
        slot.last = Some(now);
        match outcome {
            Outcome::Count | Outcome::Slow => {
                slot.failures = 0;
                slot.warned = false;
                slot.slow = matches!(outcome, Outcome::Slow);
                slot.next = Some(now + interval(platform, live, slot.slow));
            }
            Outcome::Failed(err) => {
                slot.failures = slot.failures.saturating_add(1);
                let delay = match err {
                    ConnectorError::RateLimited { retry_after, .. } => {
                        (*retry_after).max(backoff(platform, slot.failures)).min(Duration::from_secs(24 * 3600))
                    }
                    ConnectorError::SignInNeeded(_) | ConnectorError::MissingScope { .. } => AUTH_BACKOFF,
                    _ => backoff(platform, slot.failures),
                };
                if slot.warned {
                    tracing::debug!(%platform, metric = ?SLOTS[idx].1, error = %err, delay_s = delay.as_secs(), "channel total still failing");
                } else {
                    slot.warned = true;
                    tracing::warn!(%platform, metric = ?SLOTS[idx].1, error = %err, delay_s = delay.as_secs(), "couldn't read a channel total");
                }
                slot.next = Some(now + delay);
            }
        }
    }

    /// A poll that started before the connector changed (a new sign-in) says nothing about the
    /// new one: ask again soon.
    pub(crate) fn restart(&mut self, idx: usize, now: Instant) {
        self.slots[idx] = Slot { next: Some(now + INITIAL_DELAY), ..Slot::default() };
    }
}

/// The totals as the API and overlays see them: platform, then total.
pub type ChannelTotalsView = BTreeMap<String, BTreeMap<String, ChannelTotal>>;

#[derive(Debug, Default)]
pub(crate) struct Totals {
    map: HashMap<(Platform, TotalMetric), ChannelTotal>,
    /// Totals whose last save failed: they are saved again (the current value) until it works.
    /// A newer value or a disconnect takes them off the list.
    unsaved: HashSet<(Platform, TotalMetric)>,
    /// Platforms with a saved account at start: their cached totals show before the connector is up.
    accounts: HashSet<Platform>,
}

impl Totals {
    /// The totals of the platforms that are `connected` (a cached total of a platform that isn't
    /// signed in never shows).
    fn view(&self, connected: impl Fn(Platform) -> bool) -> ChannelTotalsView {
        let mut out = ChannelTotalsView::new();
        for ((p, m), t) in self.map.iter().filter(|((p, _), _)| connected(*p) || self.accounts.contains(p)) {
            out.entry(platform_key(*p).to_string()).or_default().insert(m.as_str().to_string(), t.clone());
        }
        out
    }
}

/// Whether two totals say the same thing (the time of the last answer aside).
fn same(a: &ChannelTotal, b: &ChannelTotal) -> bool {
    ChannelTotal { updated_at: None, ..a.clone() } == ChannelTotal { updated_at: None, ..b.clone() }
}

fn failure_reason(err: &ConnectorError) -> &'static str {
    match err {
        ConnectorError::SignInNeeded(_) | ConnectorError::MissingScope { .. } => "reconnect",
        _ => "failed",
    }
}

impl Engine {
    /// The last known totals of every connected platform (`GET /channel-totals`).
    pub fn channel_totals(&self) -> ChannelTotalsView {
        let live: Vec<Platform> = TOTAL_PLATFORMS.iter().copied().filter(|p| self.connector(*p).is_some()).collect();
        self.inner.totals.lock().unwrap_or_else(|p| p.into_inner()).view(|p| live.contains(&p))
    }

    /// Reads the saved totals (and which accounts are signed in) at start, so a counter has a number
    /// before the first poll.
    pub async fn load_channel_totals(&self) {
        let _io = self.inner.totals_io.lock().await;
        let loaded = self.db(|s| Ok((repo::channel_totals::list(s)?, repo::settings::accounts(s)?))).await;
        match loaded {
            Ok((rows, accounts)) => {
                let mut t = self.inner.totals.lock().unwrap_or_else(|p| p.into_inner());
                for (p, m, total) in rows {
                    t.map.insert((p, m), total);
                }
                t.accounts = accounts
                    .iter()
                    .filter_map(|a| serde_json::from_value::<Platform>(json!(a.platform)).ok())
                    .collect();
            }
            Err(err) => tracing::warn!(%err, "couldn't read the saved channel totals"),
        }
    }

    /// Changes one total from what it is now (`f` gets the current one and answers the new one, or
    /// `None` to leave it), saves it and tells the overlays. One change at a time, and none while an
    /// account is being disconnected: a late answer can't bring a forgotten total back. With `from`,
    /// the change is dropped unless that connector is still the platform's (a poll that was running
    /// when another account signed in).
    async fn change_channel_total(
        &self,
        platform: Platform,
        metric: TotalMetric,
        from: Option<&Arc<dyn Connector>>,
        f: impl FnOnce(Option<&ChannelTotal>) -> Option<ChannelTotal>,
    ) {
        let _io = self.inner.totals_io.lock().await;
        if let Some(sent) = from
            && !self.connector(platform).is_some_and(|cur| Arc::ptr_eq(&cur, sent))
        {
            return;
        }
        let (changed, pending) = {
            let mut t = self.inner.totals.lock().unwrap_or_else(|p| p.into_inner());
            let Some(total) = f(t.map.get(&(platform, metric))) else { return };
            let changed = t.map.get(&(platform, metric)).is_none_or(|old| !same(old, &total));
            t.map.insert((platform, metric), total);
            (changed, t.unsaved.contains(&(platform, metric)))
        };
        if changed || pending {
            self.save_current_total(platform, metric).await;
        }
        if changed {
            self.push_channel_totals();
        }
    }

    /// Stores one total (see [`Self::change_channel_total`]).
    #[cfg(test)]
    async fn set_channel_total(&self, platform: Platform, metric: TotalMetric, total: ChannelTotal) {
        self.change_channel_total(platform, metric, None, |_| Some(total)).await;
    }

    /// Saves what a total is now. A failed save is remembered and tried again (`flush_unsaved_totals`):
    /// Kick's followers are never polled again, so a lost save would stay lost after a restart.
    /// Called with the io lock held.
    async fn save_current_total(&self, platform: Platform, metric: TotalMetric) {
        let current = self.inner.totals.lock().unwrap_or_else(|p| p.into_inner()).map.get(&(platform, metric)).cloned();
        let Some(total) = current else {
            self.inner.totals.lock().unwrap_or_else(|p| p.into_inner()).unsaved.remove(&(platform, metric));
            return;
        };
        let saved = self.db(move |s| repo::channel_totals::save(s, platform, metric, &total)).await;
        let mut t = self.inner.totals.lock().unwrap_or_else(|p| p.into_inner());
        match saved {
            Ok(()) => {
                t.unsaved.remove(&(platform, metric));
            }
            Err(err) => {
                tracing::warn!(%err, %platform, ?metric, "couldn't save a channel total; trying again");
                let first = t.unsaved.insert((platform, metric));
                drop(t);
                if first {
                    // The loop looks again, so the retry is on its clock.
                    self.wake_viewer_poller();
                }
            }
        }
    }

    pub(crate) fn has_unsaved_totals(&self) -> bool {
        !self.inner.totals.lock().unwrap_or_else(|p| p.into_inner()).unsaved.is_empty()
    }

    /// Saves again the totals whose save failed (their current value).
    pub(crate) async fn flush_unsaved_totals(&self) {
        let _io = self.inner.totals_io.lock().await;
        let keys: Vec<_> =
            self.inner.totals.lock().unwrap_or_else(|p| p.into_inner()).unsaved.iter().copied().collect();
        for (p, m) in keys {
            self.save_current_total(p, m).await;
        }
    }

    /// Saves a signed-in account. If it is not the account that was signed in on that platform
    /// before, the old channel's totals go with it (in the same transaction and from memory), so a
    /// counter never shows one channel's number under another's name.
    pub(crate) async fn save_signed_in_account(
        &self,
        account: repo::settings::Account,
    ) -> Result<(), crate::EngineError> {
        let platform = serde_json::from_value::<Platform>(json!(account.platform)).ok();
        let dropped = {
            let _io = self.inner.totals_io.lock().await;
            let dropped =
                self.db(move |s| repo::channel_totals::save_account_dropping_other_totals(s, &account)).await?;
            if dropped && let Some(platform) = platform {
                let mut t = self.inner.totals.lock().unwrap_or_else(|p| p.into_inner());
                t.map.retain(|(p, _), _| *p != platform);
                t.unsaved.retain(|(p, _)| *p != platform);
                drop(t);
                // The old account's connector must not stay registered while the new account's
                // is not yet (Kick subscribes to events in between): a reading still running for
                // the old channel would pass the "still the platform's connector" check and save
                // its number again under the new account.
                self.unregister_connector(platform);
            }
            dropped
        };
        if dropped {
            self.push_channel_totals();
        }
        Ok(())
    }

    /// Sends the totals to the overlays that have a counter.
    pub(crate) fn push_channel_totals(&self) {
        self.send_overlay(OverlayFrame::new(
            Audience::Widget(WidgetKind::Counter),
            self.next_seq(),
            "state",
            &json!({ "channel_totals": self.channel_totals() }),
        ));
    }

    /// An account is disconnected: the account and its totals go in one transaction (Kick's count
    /// starts again on a new sign-in), with no total write in between, and then the connector.
    pub(crate) async fn remove_account_and_totals(&self, platform: Platform) -> Result<(), crate::EngineError> {
        let had = {
            let _io = self.inner.totals_io.lock().await;
            self.db(move |s| repo::channel_totals::remove_account_and_totals(s, platform)).await?;
            let had = {
                let mut t = self.inner.totals.lock().unwrap_or_else(|p| p.into_inner());
                let before = t.map.len();
                t.map.retain(|(p, _), _| *p != platform);
                t.unsaved.retain(|(p, _)| *p != platform);
                t.accounts.remove(&platform);
                t.map.len() != before
            };
            // Still under the lock: a write that was waiting finds no connector and goes nowhere.
            self.unregister_connector(platform);
            had
        };
        if had {
            self.push_channel_totals();
        }
        Ok(())
    }

    /// A live follow or subscription moves its number now, instead of at the next poll. Only a live
    /// event does: a test button, a replay or a backfill is not someone who just arrived. A hidden or
    /// unavailable total doesn't move; the next poll puts any difference right.
    pub(crate) async fn channel_totals_saw(&self, e: &Event) {
        if e.origin != Origin::Live {
            return;
        }
        let (metric, by) = match &e.kind {
            EventKind::Follow { .. } => (TotalMetric::Followers, 1),
            // A new subscriber (not a renewal); a gifted one is counted by its gift batch.
            EventKind::Subscription { months, gifted_by: None, .. } if *months <= 1 => (TotalMetric::PaidSubs, 1),
            EventKind::GiftBatch { count, .. } => (TotalMetric::PaidSubs, u64::from(*count)),
            _ => return,
        };
        let platform = e.platform;
        if !has_total(platform, metric) {
            return;
        }
        let at = now().0;
        let signed_in = self.connector(platform).is_some();
        self.change_channel_total(platform, metric, None, |current| match current {
            Some(t) => t.bumped(by, at),
            // Kick's followers start at the first follow Ferrocast sees (and never once it is signed out).
            None if counted_by_events(platform, metric) && signed_in => Some(ChannelTotal::counted(by, at)),
            None => None,
        })
        .await;
    }

    /// Makes sure a Kick follower count exists once Kick is connected (it counts from there).
    async fn start_counted_totals(&self, conns: &Conns) {
        for (p, m) in [(Platform::Kick, TotalMetric::Followers)] {
            let Some(pi) = platform_index(p) else { continue };
            if let Some(c) = &conns[pi] {
                self.change_channel_total(p, m, Some(c), |cur| {
                    cur.is_none().then(|| ChannelTotal::counted(0, now().0))
                })
                .await;
            }
        }
    }

    /// Records what a platform answered (or that it failed) for one total. Returns whether it was a
    /// number. The answer is dropped if the platform's connector changed while it was being asked.
    async fn apply_reading(
        &self,
        idx: usize,
        from: &Arc<dyn Connector>,
        res: &Result<TotalReading, ConnectorError>,
    ) -> bool {
        let (platform, metric) = SLOTS[idx];
        let at = now().0;
        match res {
            Ok(reading) => {
                let total = ChannelTotal::from_reading(reading, at);
                self.change_channel_total(platform, metric, Some(from), |_| Some(total)).await;
                matches!(reading, TotalReading::Count { .. })
            }
            // The platform gives no such number: nothing to show, nothing to retry.
            Err(ConnectorError::NotSupported { .. }) => false,
            Err(err) => {
                let reason = failure_reason(err);
                self.change_channel_total(platform, metric, Some(from), |old| {
                    Some(match old {
                        // The last good number stays, marked.
                        Some(t) => t.failed(reason),
                        None => ChannelTotal {
                            value: None,
                            status: TotalStatus::Error,
                            reason: Some(reason.into()),
                            rounded: false,
                            since_connected: false,
                            updated_at: None,
                        },
                    })
                })
                .await;
                false
            }
        }
    }
}

async fn poll_one(c: Option<Arc<dyn Connector>>, metric: TotalMetric) -> Option<Result<TotalReading, ConnectorError>> {
    Some(c?.channel_total(metric).await)
}

pub(crate) async fn run(engine: Engine) {
    run_with_clock(engine, Arc::new(TokioClock), Arc::new(Notify::new())).await;
}

fn connectors(engine: &Engine) -> Conns {
    [engine.connector(Platform::Twitch), engine.connector(Platform::Youtube), engine.connector(Platform::Kick)]
}

pub(crate) async fn run_with_clock<C: Clock>(engine: Engine, clock: Arc<C>, stop: Arc<Notify>) {
    let mut schedule = Schedule::default();
    let mut last_flush: Option<Instant> = None;
    let mut wake_rx = engine.inner.viewer_wake.subscribe();
    let _ = wake_rx.borrow_and_update();
    loop {
        let (live, _) = live_snapshot(&engine);
        let conns = connectors(&engine);
        engine.start_counted_totals(&conns).await;
        schedule.sync(live, &conns, clock.now());
        // A save that failed is tried again, not lost.
        if engine.has_unsaved_totals()
            && last_flush.is_none_or(|t| clock.now().saturating_duration_since(t) >= SAVE_RETRY)
        {
            engine.flush_unsaved_totals().await;
            last_flush = Some(clock.now());
        }

        let due = schedule.due(clock.now());
        if due.iter().any(|d| *d) {
            let targets: Vec<Option<Arc<dyn Connector>>> =
                SLOTS.iter().enumerate().map(|(i, (p, _))| if due[i] { engine.connector(*p) } else { None }).collect();
            let results = futures_util::future::join_all(
                targets.iter().zip(SLOTS.iter()).map(|(c, (_, m))| poll_one(c.clone(), *m)),
            )
            .await;
            let end = clock.now();
            let (live, has_conn) = live_snapshot(&engine);
            for (idx, maybe) in results.into_iter().enumerate() {
                let Some(res) = maybe else { continue };
                let (platform, _) = SLOTS[idx];
                let Some(pi) = platform_index(platform) else { continue };
                let same_conn = match (&targets[idx], engine.connector(platform)) {
                    (Some(sent), Some(cur)) => Arc::ptr_eq(sent, &cur),
                    _ => false,
                };
                if !has_conn[pi] || !same_conn {
                    // Signed out or signed in as someone else while asking: not this channel's number.
                    if has_conn[pi] {
                        schedule.restart(idx, end);
                    }
                    continue;
                }
                let Some(sent) = &targets[idx] else { continue };
                let counted = engine.apply_reading(idx, sent, &res).await;
                let outcome = match &res {
                    Err(ConnectorError::NotSupported { .. }) => Outcome::Slow,
                    Err(err) => Outcome::Failed(err),
                    Ok(_) if counted => Outcome::Count,
                    Ok(_) => Outcome::Slow,
                };
                schedule.record(idx, &outcome, live[pi], end);
            }
            schedule.sync(live, &connectors(&engine), end);
        }

        let mut next = schedule.next_deadline();
        if engine.has_unsaved_totals() {
            let retry = last_flush.map_or(clock.now(), |t| t + SAVE_RETRY);
            next = Some(next.map_or(retry, |n| n.min(retry)));
        }
        tokio::select! {
            _ = stop.notified() => return,
            changed = wake_rx.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = clock.wait_until(next) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use ferrocast_core::event::{Actor, Millis, Tier};
    use ferrocast_core::moderation::{Capabilities, ModeChange};
    use serde_json::Value;

    use super::*;
    use crate::viewers::tests::FakeClock;

    #[derive(Debug)]
    struct MockTotals {
        platform: Platform,
        calls: Mutex<Vec<TotalMetric>>,
        script: Mutex<VecDeque<Result<TotalReading, ConnectorError>>>,
        fallback: Mutex<Result<TotalReading, ConnectorError>>,
        total_calls: AtomicUsize,
    }

    impl MockTotals {
        fn new(platform: Platform, fallback: Result<TotalReading, ConnectorError>) -> Arc<Self> {
            Arc::new(MockTotals {
                platform,
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(VecDeque::new()),
                fallback: Mutex::new(fallback),
                total_calls: AtomicUsize::new(0),
            })
        }

        fn push(&self, items: impl IntoIterator<Item = Result<TotalReading, ConnectorError>>) {
            self.script.lock().unwrap().extend(items);
        }

        fn calls(&self) -> usize {
            self.total_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Connector for MockTotals {
        fn platform(&self) -> Platform {
            self.platform
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn send_chat(&self, _text: &str, _reply_to: Option<&str>) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn delete_message(&self, _id: &str) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn timeout(&self, _u: &str, _s: u32, _r: Option<&str>) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn ban(&self, _u: &str, _r: Option<&str>) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn unban(&self, _u: &str) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn set_mode(&self, _c: ModeChange) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn channel_total(&self, metric: TotalMetric) -> ferrocast_connector::Result<TotalReading> {
            self.total_calls.fetch_add(1, Ordering::SeqCst);
            self.calls.lock().unwrap().push(metric);
            if let Some(next) = self.script.lock().unwrap().pop_front() {
                return next;
            }
            self.fallback.lock().unwrap().clone()
        }
    }

    /// One stable connector per platform, so a schedule can tell "the same" from "another account".
    struct Fleet([Arc<dyn Connector>; 3]);

    impl Fleet {
        fn new() -> Self {
            Fleet([
                MockTotals::new(Platform::Twitch, count(1)),
                MockTotals::new(Platform::Youtube, count(1)),
                MockTotals::new(Platform::Kick, count(1)),
            ])
        }

        fn pick(&self, has: [bool; 3]) -> Conns {
            std::array::from_fn(|i| has[i].then(|| self.0[i].clone()))
        }
    }

    /// Signs the three platforms in (their connectors answer a plain count).
    fn sign_in_everywhere(eng: &Engine) {
        for p in TOTAL_PLATFORMS {
            eng.register_connector(MockTotals::new(p, count(1)));
        }
    }

    async fn test_engine() -> (Engine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let eng = Engine::start_with_secrets(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
        eng.stop_viewer_poller();
        eng.stop_channel_totals_poller();
        (eng, dir)
    }

    fn count(value: u64) -> Result<TotalReading, ConnectorError> {
        Ok(TotalReading::Count { value, rounded: false })
    }

    fn net(platform: Platform) -> ConnectorError {
        ConnectorError::Network { platform, message: "blip".into() }
    }

    fn total(eng: &Engine, platform: &str, metric: &str) -> Option<ChannelTotal> {
        eng.channel_totals().get(platform)?.get(metric).cloned()
    }

    fn live_event(platform: Platform, kind: EventKind) -> Event {
        Event::live(platform, None, Millis(1_000), kind)
    }

    #[tokio::test]
    async fn a_different_account_signing_in_does_not_inherit_the_old_totals() {
        let (eng, _d) = test_engine().await;
        let account = |id: &str| ferrocast_store::repo::settings::Account {
            platform: "twitch".into(),
            user_id: id.into(),
            login: "l".into(),
            display_name: "L".into(),
            avatar_url: None,
            scopes: vec![],
            connected_at: 0,
        };
        eng.save_signed_in_account(account("A")).await.unwrap();
        eng.register_connector(MockTotals::new(Platform::Twitch, count(1)));
        eng.set_channel_total(Platform::Twitch, TotalMetric::Followers, ChannelTotal::count(500, false, now().0)).await;
        // The same account again keeps its number.
        eng.save_signed_in_account(account("A")).await.unwrap();
        assert_eq!(total(&eng, "twitch", "followers").unwrap().value, Some(500));
        // Another account on Twitch starts from nothing, in memory and on disk.
        eng.save_signed_in_account(account("B")).await.unwrap();
        assert!(total(&eng, "twitch", "followers").is_none());
        assert!(saved(&eng).await.is_empty());
    }

    #[tokio::test]
    async fn a_reading_for_the_old_account_that_lands_after_the_switch_is_dropped() {
        let (eng, _d) = test_engine().await;
        let account = |id: &str| ferrocast_store::repo::settings::Account {
            platform: "kick".into(),
            user_id: id.into(),
            login: "l".into(),
            display_name: "L".into(),
            avatar_url: None,
            scopes: vec![],
            connected_at: 0,
        };
        eng.save_signed_in_account(account("A")).await.unwrap();
        let old: Arc<dyn Connector> = MockTotals::new(Platform::Kick, count(1));
        eng.register_connector(old.clone());
        // Kick's sign-in saves the new account, then waits on the network before its own
        // connector exists: the old one is still what a late reading is checked against.
        eng.save_signed_in_account(account("B")).await.unwrap();
        eng.change_channel_total(Platform::Kick, TotalMetric::Followers, Some(&old), |_| {
            Some(ChannelTotal::count(999, false, now().0))
        })
        .await;
        assert!(total(&eng, "kick", "followers").is_none(), "A's number must not show under B");
        assert!(saved(&eng).await.is_empty(), "and must not be saved");
    }

    // ------------------------------------------------------------------ schedule

    #[test]
    fn rates_follow_the_stream_and_the_platform() {
        assert_eq!(interval(Platform::Youtube, true, false), Duration::from_secs(300));
        assert_eq!(interval(Platform::Youtube, false, false), Duration::from_secs(900));
        assert_eq!(interval(Platform::Twitch, true, false), Duration::from_secs(60));
        assert_eq!(interval(Platform::Twitch, false, false), Duration::from_secs(300));
        assert_eq!(interval(Platform::Kick, true, false), Duration::from_secs(60));
        assert_eq!(interval(Platform::Twitch, true, true), Duration::from_secs(900), "hidden or not given: slow");
    }

    #[test]
    fn a_platform_that_is_not_connected_is_never_asked_and_a_stream_changes_the_pace() {
        let mut s = Schedule::default();
        let f = Fleet::new();
        let t0 = Instant::now();
        s.sync([false; 3], &f.pick([false; 3]), t0);
        assert_eq!(s.next_deadline(), None);
        assert_eq!(s.due(t0 + Duration::from_secs(10_000)), [false; 4]);

        // Only YouTube connected: its one slot is asked after the first short wait, the others never.
        s.sync([false; 3], &f.pick([false, true, false]), t0);
        assert_eq!(s.due(t0 + INITIAL_DELAY), [false, false, true, false]);
        s.record(2, &Outcome::Count, false, t0 + INITIAL_DELAY);
        let t1 = t0 + INITIAL_DELAY;
        assert_eq!(s.next_deadline(), Some(t1 + Duration::from_secs(900)), "offline: 15 minutes");

        // The stream starts: the next ask comes at the live pace, counted from the last ask.
        s.sync([false, true, false], &f.pick([false, true, false]), t1 + Duration::from_secs(10));
        assert_eq!(s.next_deadline(), Some(t1 + Duration::from_secs(300)));

        // Disconnecting forgets the slot.
        s.sync([false; 3], &f.pick([false; 3]), t1 + Duration::from_secs(20));
        assert_eq!(s.next_deadline(), None);
    }

    #[test]
    fn errors_back_off_and_a_success_resets() {
        let mut s = Schedule::default();
        let f = Fleet::new();
        let t0 = Instant::now();
        s.sync([true, false, false], &f.pick([true, false, false]), t0);
        let mut now = t0 + INITIAL_DELAY;
        let err = net(Platform::Twitch);
        let mut waits = Vec::new();
        for _ in 0..6 {
            assert!(s.due(now)[0]);
            s.record(0, &Outcome::Failed(&err), true, now);
            let next = s.slots[0].next.unwrap();
            // A liveness sync in between must not shorten a backoff.
            s.sync([true, false, false], &f.pick([true, false, false]), now + Duration::from_secs(1));
            assert_eq!(s.slots[0].next, Some(next));
            waits.push(next - now);
            now = next;
        }
        let secs: Vec<u64> = waits.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, vec![120, 240, 480, 900, 900, 900], "doubles from the live pace, capped at 15 minutes");

        s.record(0, &Outcome::Count, true, now);
        assert_eq!(s.slots[0].next, Some(now + Duration::from_secs(60)), "a success is back to the live pace");
    }

    #[test]
    fn rate_limits_sign_in_trouble_and_hidden_totals_wait_as_told() {
        let mut s = Schedule::default();
        let f = Fleet::new();
        let t0 = Instant::now();
        s.sync([false, true, false], &f.pick([false, true, false]), t0);
        let rl = ConnectorError::RateLimited { platform: Platform::Youtube, retry_after: Duration::from_secs(7200) };
        s.record(2, &Outcome::Failed(&rl), true, t0);
        assert_eq!(s.next_deadline(), Some(t0 + Duration::from_secs(7200)), "the quota's reset time is honoured");

        let sign_in = ConnectorError::SignInNeeded(Platform::Youtube);
        s.record(2, &Outcome::Failed(&sign_in), true, t0);
        assert_eq!(s.next_deadline(), Some(t0 + AUTH_BACKOFF), "no hammering a platform that needs a sign-in");

        s.record(2, &Outcome::Slow, true, t0);
        assert_eq!(s.next_deadline(), Some(t0 + POLL_SLOW));
        // And a stream starting doesn't speed up a total the platform doesn't give.
        s.sync([false, true, false], &f.pick([false, true, false]), t0 + Duration::from_secs(1));
        assert_eq!(s.next_deadline(), Some(t0 + POLL_SLOW));
    }

    // ------------------------------------------------------------------ the poller

    #[tokio::test]
    async fn the_poller_asks_only_connected_platforms_at_the_right_pace_and_backs_off() {
        let (eng, _d) = test_engine().await;
        let tw = MockTotals::new(Platform::Twitch, count(1904));
        let yt = MockTotals::new(Platform::Youtube, Ok(TotalReading::Count { value: 4250, rounded: true }));
        eng.register_connector(tw.clone());
        // YouTube is not connected yet.

        let clock = FakeClock::new();
        let stop = Arc::new(Notify::new());
        let handle = tokio::spawn(run_with_clock(eng.clone(), clock.clone(), stop.clone()));

        // Connected Twitch: followers and subscribers asked once, after the first short wait.
        let (g0, dl0) = clock.wait_sleep_after(0).await;
        assert_eq!(dl0, Some(clock.origin + INITIAL_DELAY));
        assert_eq!(tw.calls(), 0);
        tw.push([count(1904), Ok(TotalReading::Unavailable { reason: "needs_affiliate" })]);
        clock.advance(INITIAL_DELAY);
        let (g1, dl1) = clock.wait_sleep_after(g0).await;
        assert_eq!(*tw.calls.lock().unwrap(), vec![TotalMetric::Followers, TotalMetric::PaidSubs]);
        assert_eq!(yt.calls(), 0, "a platform that isn't connected is never asked");
        let f = total(&eng, "twitch", "followers").unwrap();
        assert_eq!((f.value, f.status), (Some(1904), TotalStatus::Ok));
        let s = total(&eng, "twitch", "paid_subs").unwrap();
        assert_eq!((s.value, s.status, s.reason.as_deref()), (None, TotalStatus::Unavailable, Some("needs_affiliate")));
        // Offline: followers again in 5 min; the unavailable subs total only in 15.
        assert_eq!(dl1, Some(clock.origin + INITIAL_DELAY + Duration::from_secs(300)));

        // Followers keep failing: backoff doubles from the live pace, the last good number stays marked.
        tw.push([Err(net(Platform::Twitch)), Err(net(Platform::Twitch))]);
        clock.advance(Duration::from_secs(300));
        let (g2, dl2) = clock.wait_sleep_after(g1).await;
        assert_eq!(tw.calls(), 3);
        let f = total(&eng, "twitch", "followers").unwrap();
        assert_eq!((f.value, f.status, f.reason.as_deref()), (Some(1904), TotalStatus::Error, Some("failed")));
        let t_fail1 = clock.origin + INITIAL_DELAY + Duration::from_secs(300);
        assert_eq!(dl2, Some(t_fail1 + Duration::from_secs(120)), "1st failure: 2 x the live pace");

        clock.advance(Duration::from_secs(120));
        let (g3, dl3) = clock.wait_sleep_after(g2).await;
        assert_eq!(tw.calls(), 4);
        assert_eq!(dl3, Some(t_fail1 + Duration::from_secs(120 + 240)), "2nd failure: doubled again");

        // It recovers: the number is fresh and the status is ok again.
        tw.push([count(1910)]);
        clock.advance(Duration::from_secs(240));
        let (g4, _) = clock.wait_sleep_after(g3).await;
        let f = total(&eng, "twitch", "followers").unwrap();
        assert_eq!((f.value, f.status, f.reason), (Some(1910), TotalStatus::Ok, None));

        // YouTube connects: asked after the short wait, rounded flag kept.
        eng.register_connector(yt.clone());
        let (g5, _) = clock.wait_sleep_after(g4).await;
        clock.advance(INITIAL_DELAY);
        let (_g6, _) = clock.wait_sleep_after(g5).await;
        assert_eq!(*yt.calls.lock().unwrap(), vec![TotalMetric::Followers], "YouTube has one total to read");
        let y = total(&eng, "youtube", "followers").unwrap();
        assert_eq!((y.value, y.rounded, y.status), (Some(4250), true, TotalStatus::Ok));

        stop.notify_one();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn a_hidden_youtube_count_has_no_number_and_a_quota_stop_keeps_the_last_one() {
        let (eng, _d) = test_engine().await;
        let yt = MockTotals::new(Platform::Youtube, Ok(TotalReading::Hidden));
        eng.register_connector(yt.clone());
        let clock = FakeClock::new();
        let stop = Arc::new(Notify::new());
        let handle = tokio::spawn(run_with_clock(eng.clone(), clock.clone(), stop.clone()));
        let (g0, _) = clock.wait_sleep_after(0).await;

        clock.advance(INITIAL_DELAY);
        let (g1, dl1) = clock.wait_sleep_after(g0).await;
        let y = total(&eng, "youtube", "followers").unwrap();
        assert_eq!((y.value, y.status, y.reason.as_deref()), (None, TotalStatus::Hidden, Some("hidden")));
        assert_eq!(dl1, Some(clock.origin + INITIAL_DELAY + POLL_SLOW), "hidden: looked at again only slowly");

        // The count shows again; later the day's quota is gone.
        yt.push([
            Ok(TotalReading::Count { value: 5000, rounded: true }),
            Err(ConnectorError::RateLimited {
                platform: Platform::Youtube,
                retry_after: Duration::from_secs(3 * 3600),
            }),
        ]);
        clock.advance(POLL_SLOW);
        let (g2, _) = clock.wait_sleep_after(g1).await;
        assert_eq!(total(&eng, "youtube", "followers").unwrap().value, Some(5000));

        let t2 = clock.origin + INITIAL_DELAY + POLL_SLOW;
        clock.advance(POLL_SLOW);
        let (g3, dl3) = clock.wait_sleep_after(g2).await;
        assert_eq!(dl3, Some(t2 + POLL_SLOW + Duration::from_secs(3 * 3600)), "waits for the quota reset");
        let y = total(&eng, "youtube", "followers").unwrap();
        assert_eq!((y.value, y.status, y.rounded), (Some(5000), TotalStatus::Error, true), "last good number kept");
        let calls = yt.calls();
        clock.advance(Duration::from_secs(3600));
        assert_eq!(yt.calls(), calls, "no request while the quota is gone");
        let _ = g3;

        stop.notify_one();
        handle.await.unwrap();
    }

    #[derive(Debug)]
    struct BlockingTotals {
        entered: Arc<tokio::sync::Semaphore>,
        release: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait]
    impl Connector for BlockingTotals {
        fn platform(&self) -> Platform {
            Platform::Twitch
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn send_chat(&self, _text: &str, _reply_to: Option<&str>) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn delete_message(&self, _id: &str) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn timeout(&self, _u: &str, _s: u32, _r: Option<&str>) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn ban(&self, _u: &str, _r: Option<&str>) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn unban(&self, _u: &str) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn set_mode(&self, _c: ModeChange) -> ferrocast_connector::Result<()> {
            Ok(())
        }
        async fn channel_total(&self, _metric: TotalMetric) -> ferrocast_connector::Result<TotalReading> {
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            count(999)
        }
    }

    #[tokio::test]
    async fn an_answer_that_arrives_after_the_account_changed_is_dropped() {
        let (eng, _d) = test_engine().await;
        let entered = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        eng.register_connector(Arc::new(BlockingTotals { entered: entered.clone(), release: release.clone() }));
        let clock = FakeClock::new();
        let stop = Arc::new(Notify::new());
        let handle = tokio::spawn(run_with_clock(eng.clone(), clock.clone(), stop.clone()));
        let (g0, _) = clock.wait_sleep_after(0).await;

        // Both Twitch totals are being asked of the first account when the sign-in changes.
        clock.advance(INITIAL_DELAY);
        entered.acquire_many(2).await.unwrap().forget();
        let new = MockTotals::new(Platform::Twitch, count(222));
        eng.register_connector(new.clone());
        release.add_permits(2);
        let (g1, _) = clock.wait_sleep_after(g0).await;
        assert!(total(&eng, "twitch", "followers").is_none(), "the old account's 999 must not be shown");
        assert_eq!(new.calls(), 0);

        // The new account is asked soon, and its number is the one shown.
        clock.advance(INITIAL_DELAY);
        let (_g2, _) = clock.wait_sleep_after(g1).await;
        assert_eq!(new.calls(), 2);
        assert_eq!(total(&eng, "twitch", "followers").unwrap().value, Some(222));

        stop.notify_one();
        handle.await.unwrap();
    }

    // ------------------------------------------------------------------ live events and the cache

    #[tokio::test]
    async fn a_live_follow_or_subscription_moves_the_number_between_polls() {
        let (eng, _d) = test_engine().await;
        sign_in_everywhere(&eng);
        let at = now().0;
        eng.set_channel_total(Platform::Twitch, TotalMetric::Followers, ChannelTotal::count(100, false, at)).await;
        eng.set_channel_total(Platform::Twitch, TotalMetric::PaidSubs, ChannelTotal::count(20, false, at)).await;
        eng.set_channel_total(Platform::Youtube, TotalMetric::Followers, ChannelTotal::count(4250, true, at)).await;
        let mut frames = eng.subscribe_overlays();

        eng.ingest(live_event(Platform::Twitch, EventKind::Follow { actor: Actor::named(Platform::Twitch, "f1") }))
            .await;
        assert_eq!(total(&eng, "twitch", "followers").unwrap().value, Some(101));

        // A new subscriber counts; a renewal doesn't; a gifted one is counted by its batch.
        let sub = |name: &str, months: u32, gifted: bool| EventKind::Subscription {
            actor: Actor::named(Platform::Twitch, name),
            tier: Tier::Tier1,
            months,
            message: None,
            gifted_by: gifted.then(|| Actor::anonymous(Platform::Twitch)),
        };
        eng.ingest(live_event(Platform::Twitch, sub("s1", 1, false))).await;
        assert_eq!(total(&eng, "twitch", "paid_subs").unwrap().value, Some(21));
        eng.ingest(live_event(Platform::Twitch, sub("s2", 7, false))).await;
        assert_eq!(total(&eng, "twitch", "paid_subs").unwrap().value, Some(21), "a renewal is not a new subscriber");
        eng.ingest(live_event(Platform::Twitch, sub("s3", 1, true))).await;
        assert_eq!(total(&eng, "twitch", "paid_subs").unwrap().value, Some(21), "the gift batch counts the gifts");
        eng.ingest(live_event(
            Platform::Twitch,
            EventKind::GiftBatch { gifter: Actor::named(Platform::Twitch, "g"), tier: Tier::Tier1, count: 5 },
        ))
        .await;
        assert_eq!(total(&eng, "twitch", "paid_subs").unwrap().value, Some(26));

        // Not live events (a backfilled follow, a test button), and platforms that have no such
        // total (YouTube has no follow event, and its subscribers are not a live count), don't move it.
        let mut backfill =
            live_event(Platform::Twitch, EventKind::Follow { actor: Actor::named(Platform::Twitch, "f2") });
        backfill.origin = Origin::Backfill;
        eng.ingest(backfill).await;
        let mut test = live_event(Platform::Twitch, EventKind::Follow { actor: Actor::named(Platform::Twitch, "f3") });
        test.origin = Origin::Test;
        eng.ingest(test).await;
        // A replay (the streamer pressed "replay" on an old follow) is not someone who just arrived.
        let mut replay =
            live_event(Platform::Twitch, EventKind::Follow { actor: Actor::named(Platform::Twitch, "f4") });
        replay.origin = Origin::Replay;
        eng.ingest(replay).await;
        let mut replayed_sub = live_event(Platform::Twitch, sub("s9", 1, false));
        replayed_sub.origin = Origin::Replay;
        eng.ingest(replayed_sub).await;
        eng.ingest(live_event(Platform::Youtube, sub("m1", 1, false))).await;
        assert_eq!(total(&eng, "twitch", "followers").unwrap().value, Some(101));
        assert_eq!(total(&eng, "twitch", "paid_subs").unwrap().value, Some(26));
        let y = total(&eng, "youtube", "followers").unwrap();
        assert_eq!((y.value, y.rounded), (Some(4250), true), "YouTube's number only changes at a poll");
        assert!(total(&eng, "youtube", "paid_subs").is_none());

        // The overlays that have a counter were told, once per change, with the new numbers.
        let mut pushed = Vec::new();
        while let Ok(f) = frames.try_recv() {
            if matches!(f.audience, Audience::Widget(WidgetKind::Counter)) {
                let v: Value = serde_json::from_str(&f.text).unwrap();
                assert_eq!(v["type"], "state");
                pushed.push(v["data"]["channel_totals"]["twitch"]["followers"]["value"].as_u64().unwrap());
            }
        }
        assert_eq!(pushed, vec![101, 101, 101], "three changes pushed (a follower, a subscriber, a gift batch)");
    }

    #[tokio::test]
    async fn a_hidden_or_unavailable_total_does_not_move_on_a_live_event() {
        let (eng, _d) = test_engine().await;
        sign_in_everywhere(&eng);
        let at = now().0;
        eng.set_channel_total(
            Platform::Twitch,
            TotalMetric::PaidSubs,
            ChannelTotal::from_reading(&TotalReading::Unavailable { reason: "needs_affiliate" }, at),
        )
        .await;
        eng.ingest(live_event(
            Platform::Twitch,
            EventKind::Subscription {
                actor: Actor::named(Platform::Twitch, "s"),
                tier: Tier::Tier1,
                months: 1,
                message: None,
                gifted_by: None,
            },
        ))
        .await;
        let s = total(&eng, "twitch", "paid_subs").unwrap();
        assert_eq!((s.value, s.status), (None, TotalStatus::Unavailable));
        // Nothing at all known yet for Twitch followers: a follow starts nothing (the poll will).
        eng.ingest(live_event(Platform::Twitch, EventKind::Follow { actor: Actor::named(Platform::Twitch, "f") }))
            .await;
        assert!(total(&eng, "twitch", "followers").is_none());
    }

    #[tokio::test]
    async fn kick_followers_are_counted_from_the_follows_seen_since_connected() {
        let (eng, _d) = test_engine().await;
        let kick = MockTotals::new(Platform::Kick, count(612));
        eng.register_connector(kick.clone());
        let clock = FakeClock::new();
        let stop = Arc::new(Notify::new());
        let handle = tokio::spawn(run_with_clock(eng.clone(), clock.clone(), stop.clone()));
        let (_g0, _) = clock.wait_sleep_after(0).await;

        let f = total(&eng, "kick", "followers").unwrap();
        assert_eq!((f.value, f.since_connected, f.status), (Some(0), true, TotalStatus::Ok));
        for name in ["k1", "k2", "k3"] {
            eng.ingest(live_event(Platform::Kick, EventKind::Follow { actor: Actor::named(Platform::Kick, name) }))
                .await;
        }
        let f = total(&eng, "kick", "followers").unwrap();
        assert_eq!((f.value, f.since_connected), (Some(3), true));
        assert!(!kick.calls.lock().unwrap().contains(&TotalMetric::Followers), "Kick followers are never asked");

        // The count is saved, and is gone when the account is disconnected (it starts again on a new sign-in).
        eng.inner.totals.lock().unwrap().map.clear();
        eng.load_channel_totals().await;
        assert_eq!(total(&eng, "kick", "followers").unwrap().value, Some(3), "restored from the store");
        eng.remove_account_and_totals(Platform::Kick).await.unwrap();
        assert!(total(&eng, "kick", "followers").is_none());
        eng.inner.totals.lock().unwrap().map.clear();
        eng.load_channel_totals().await;
        assert!(total(&eng, "kick", "followers").is_none(), "forgotten for good");

        stop.notify_one();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn the_last_numbers_come_back_from_the_store_at_start_and_reach_a_new_overlay_page() {
        let (eng, _d) = test_engine().await;
        let at = now().0;
        eng.set_channel_total(Platform::Youtube, TotalMetric::Followers, ChannelTotal::count(4250, true, at)).await;
        eng.set_channel_total(
            Platform::Twitch,
            TotalMetric::PaidSubs,
            ChannelTotal::from_reading(&TotalReading::Hidden, at),
        )
        .await;

        // A restart: memory empty, the store has them, and the accounts are signed in (their
        // connectors are not up yet).
        eng.inner.totals.lock().unwrap().map.clear();
        assert!(eng.channel_totals().is_empty());
        eng.db(|s| {
            for p in ["youtube", "twitch"] {
                ferrocast_store::repo::settings::save_account(
                    s,
                    &ferrocast_store::repo::settings::Account {
                        platform: p.into(),
                        user_id: "1".into(),
                        login: "l".into(),
                        display_name: "L".into(),
                        avatar_url: None,
                        scopes: vec![],
                        connected_at: 0,
                    },
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
        eng.load_channel_totals().await;
        let y = total(&eng, "youtube", "followers").unwrap();
        assert_eq!((y.value, y.rounded, y.status), (Some(4250), true, TotalStatus::Ok));
        assert_eq!(total(&eng, "twitch", "paid_subs").unwrap().status, TotalStatus::Hidden);

        // An overlay page with a counter gets them in its first frame; one without doesn't.
        let o = eng.create_overlay("Counters", ferrocast_core::overlay::Preset::Blank).await.unwrap();
        let mut full = eng.overlay(&o.id).await.unwrap();
        let plain = eng.overlay_snapshot(&full).await.unwrap();
        assert!(plain["state"]["channel_totals"].is_null());
        full.widgets.push(ferrocast_core::overlay::Widget::new(
            "c1",
            WidgetKind::Counter,
            (0, 0, 400, 120),
            json!({ "preset": "followers", "look": "big_number" }),
        ));
        eng.update_overlay(full.clone()).await.unwrap();
        let snap = eng.overlay_snapshot(&full).await.unwrap();
        assert_eq!(snap["state"]["channel_totals"]["youtube"]["followers"]["value"], 4250);
        assert_eq!(snap["state"]["channel_totals"]["youtube"]["followers"]["rounded"], true);
        assert_eq!(snap["state"]["channel_totals"]["twitch"]["paid_subs"]["status"], "hidden");
    }

    // ------------------------------------------------------------------ review round: identity, saves, disconnects

    #[test]
    fn another_account_starts_the_schedule_over_but_the_same_one_keeps_its_backoff() {
        let mut s = Schedule::default();
        let f = Fleet::new();
        let t0 = Instant::now();
        let account_a = f.pick([true, false, false]);
        s.sync([false; 3], &account_a, t0);
        let mut now = t0 + INITIAL_DELAY;
        let err = net(Platform::Twitch);
        for _ in 0..4 {
            s.record(0, &Outcome::Failed(&err), false, now);
            now = s.slots[0].next.unwrap();
        }
        let backed_off = s.slots[0].next.unwrap();
        assert!(backed_off - t0 > Duration::from_secs(300), "in a long backoff");

        // The same account: the backoff stands.
        s.sync([false; 3], &account_a, now + Duration::from_secs(1));
        assert_eq!(s.slots[0].next, Some(backed_off));

        // Another account signs in: it is asked after the short first wait, with a clean slate.
        let account_b: Conns = [Some(MockTotals::new(Platform::Twitch, count(2))), None, None];
        let t1 = now + Duration::from_secs(2);
        s.sync([false; 3], &account_b, t1);
        assert_eq!(s.slots[0].failures, 0);
        assert_eq!(s.slots[0].next, Some(t1 + INITIAL_DELAY));
        assert_eq!(s.slots[1].next, Some(t1 + INITIAL_DELAY), "every total of the platform");
        // And a platform that signs out and back in is a new connector too.
        s.sync([false; 3], &[None, None, None], t1 + Duration::from_secs(1));
        assert_eq!(s.next_deadline(), None);
    }

    #[tokio::test]
    async fn a_new_sign_in_is_asked_soon_not_after_the_old_accounts_backoff() {
        let (eng, _d) = test_engine().await;
        let a = MockTotals::new(Platform::Twitch, Err(net(Platform::Twitch)));
        eng.register_connector(a.clone());
        let clock = FakeClock::new();
        let stop = Arc::new(Notify::new());
        let handle = tokio::spawn(run_with_clock(eng.clone(), clock.clone(), stop.clone()));
        let (g0, _) = clock.wait_sleep_after(0).await;

        // Account A fails: a long backoff (2 x the live pace).
        clock.advance(INITIAL_DELAY);
        let (g1, dl1) = clock.wait_sleep_after(g0).await;
        assert_eq!(a.calls(), 2);
        assert_eq!(dl1, Some(clock.origin + INITIAL_DELAY + Duration::from_secs(120)), "2 x the live pace");

        // The streamer signs in as someone else: that account is asked after the short wait.
        let b = MockTotals::new(Platform::Twitch, count(222));
        eng.register_connector(b.clone());
        let (g2, dl2) = clock.wait_sleep_after(g1).await;
        assert_eq!(dl2, Some(clock.origin + INITIAL_DELAY + INITIAL_DELAY));
        clock.advance(INITIAL_DELAY);
        let (_g3, _) = clock.wait_sleep_after(g2).await;
        assert_eq!(b.calls(), 2);
        let f = total(&eng, "twitch", "followers").unwrap();
        assert_eq!((f.value, f.status), (Some(222), TotalStatus::Ok), "B's number, not A's error");

        stop.notify_one();
        handle.await.unwrap();
    }

    async fn drop_totals_table(eng: &Engine) {
        eng.db(|s| {
            s.write(|tx| {
                tx.execute("DROP TABLE channel_totals", [])?;
                Ok(())
            })
        })
        .await
        .unwrap();
    }

    async fn create_totals_table(eng: &Engine) {
        eng.db(|s| {
            s.write(|tx| {
                tx.execute_batch(include_str!("../../store/migrations/0015_channel_totals.sql"))?;
                Ok(())
            })
        })
        .await
        .unwrap();
    }

    async fn saved(eng: &Engine) -> Vec<(Platform, TotalMetric, ChannelTotal)> {
        eng.db(repo::channel_totals::list).await.unwrap()
    }

    #[tokio::test]
    async fn a_save_that_failed_is_tried_again_with_the_newest_number() {
        let (eng, _d) = test_engine().await;
        eng.register_connector(MockTotals::new(Platform::Kick, count(612)));
        let clock = FakeClock::new();
        let stop = Arc::new(Notify::new());
        let handle = tokio::spawn(run_with_clock(eng.clone(), clock.clone(), stop.clone()));
        let (g0, _) = clock.wait_sleep_after(0).await;
        assert_eq!(saved(&eng).await.len(), 1, "Kick's count starts saved at 0");

        // The database can't take the writes for a while (a full disk, a locked file).
        drop_totals_table(&eng).await;
        eng.ingest(live_event(Platform::Kick, EventKind::Follow { actor: Actor::named(Platform::Kick, "k1") })).await;
        let (g1, _) = clock.wait_sleep_after(g0).await;
        eng.ingest(live_event(Platform::Kick, EventKind::Follow { actor: Actor::named(Platform::Kick, "k2") })).await;
        assert!(eng.has_unsaved_totals(), "remembered, not dropped");
        assert_eq!(total(&eng, "kick", "followers").unwrap().value, Some(2), "shown at once either way");

        // It comes back: the next try saves the newest number (not the first one that failed).
        create_totals_table(&eng).await;
        assert!(saved(&eng).await.is_empty());
        clock.advance(SAVE_RETRY);
        let (_g2, _) = clock.wait_sleep_after(g1).await;
        // (The poll of Kick's subscribers came due in the same 30 s and was saved too.)
        let rows = saved(&eng).await;
        let followers = rows.iter().find(|r| r.1 == TotalMetric::Followers).expect("Kick followers saved");
        assert_eq!((followers.0, followers.2.value), (Platform::Kick, Some(2)));
        assert!(!eng.has_unsaved_totals());

        stop.notify_one();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn a_disconnect_ends_a_pending_save_and_nothing_recreates_the_row() {
        let (eng, _d) = test_engine().await;
        let kick: Arc<dyn Connector> = MockTotals::new(Platform::Kick, count(612));
        eng.register_connector(kick.clone());
        let at = now().0;
        eng.set_channel_total(Platform::Kick, TotalMetric::Followers, ChannelTotal::counted(4, at)).await;
        eng.set_channel_total(Platform::Kick, TotalMetric::PaidSubs, ChannelTotal::count(41, false, at)).await;
        assert_eq!(saved(&eng).await.len(), 2);

        // A save fails, the table comes back, then the account is disconnected before the retry.
        drop_totals_table(&eng).await;
        eng.ingest(live_event(Platform::Kick, EventKind::Follow { actor: Actor::named(Platform::Kick, "k1") })).await;
        assert!(eng.has_unsaved_totals());
        create_totals_table(&eng).await;
        eng.remove_account_and_totals(Platform::Kick).await.unwrap();
        assert!(!eng.has_unsaved_totals(), "a disconnect takes it off the list");
        assert!(eng.channel_totals().is_empty());
        eng.flush_unsaved_totals().await;
        assert!(saved(&eng).await.is_empty(), "the retry did not bring the row back");

        // A poll that was already asking when the account went away answers into nothing.
        let polled = eng.apply_reading(3, &kick, &count(900)).await;
        assert!(polled, "it was a number, but for a connector that is gone");
        assert!(eng.channel_totals().is_empty());
        assert!(saved(&eng).await.is_empty());
        // So does a follow that was still on its way (Kick's count starts only while signed in).
        eng.ingest(live_event(Platform::Kick, EventKind::Follow { actor: Actor::named(Platform::Kick, "k2") })).await;
        assert!(eng.channel_totals().is_empty());
        assert!(saved(&eng).await.is_empty());

        // Signing in as another account: an answer for the old one is dropped, the new one's counts.
        let other: Arc<dyn Connector> = MockTotals::new(Platform::Kick, count(5));
        eng.register_connector(other.clone());
        eng.apply_reading(3, &kick, &count(900)).await;
        assert!(total(&eng, "kick", "paid_subs").is_none());
        eng.apply_reading(3, &other, &count(5)).await;
        assert_eq!(total(&eng, "kick", "paid_subs").unwrap().value, Some(5));
    }

    #[tokio::test]
    async fn a_real_disconnect_removes_the_account_row_and_the_totals_together() {
        let (eng, _d) = test_engine().await;
        eng.db(|s| {
            ferrocast_store::repo::settings::save_account(
                s,
                &ferrocast_store::repo::settings::Account {
                    platform: "kick".into(),
                    user_id: "1".into(),
                    login: "l".into(),
                    display_name: "L".into(),
                    avatar_url: None,
                    scopes: vec![],
                    connected_at: 0,
                },
            )
        })
        .await
        .unwrap();
        eng.register_connector(MockTotals::new(Platform::Kick, count(1)));
        eng.set_channel_total(Platform::Kick, TotalMetric::PaidSubs, ChannelTotal::count(41, false, now().0)).await;
        eng.disconnect_account(Platform::Kick).await.unwrap();
        assert!(eng.db(ferrocast_store::repo::settings::accounts).await.unwrap().is_empty());
        assert!(saved(&eng).await.is_empty());
        assert!(eng.channel_totals().is_empty());
    }

    #[tokio::test]
    async fn totals_of_a_platform_that_is_not_signed_in_never_show() {
        let (eng, _d) = test_engine().await;
        let at = now().0;
        // Saved totals, but no account and no connector for Twitch; Kick has an account row.
        eng.db(move |s| {
            repo::channel_totals::save(
                s,
                Platform::Twitch,
                TotalMetric::Followers,
                &ChannelTotal::count(7, false, at),
            )?;
            repo::channel_totals::save(s, Platform::Kick, TotalMetric::Followers, &ChannelTotal::counted(3, at))?;
            ferrocast_store::repo::settings::save_account(
                s,
                &ferrocast_store::repo::settings::Account {
                    platform: "kick".into(),
                    user_id: "1".into(),
                    login: "l".into(),
                    display_name: "L".into(),
                    avatar_url: None,
                    scopes: vec![],
                    connected_at: 0,
                },
            )
        })
        .await
        .unwrap();
        eng.load_channel_totals().await;
        assert!(total(&eng, "twitch", "followers").is_none(), "a cached total of a platform that isn't signed in");
        assert_eq!(total(&eng, "kick", "followers").unwrap().value, Some(3), "an account's cache shows at start");
        // Signing Twitch in shows what was cached for it.
        eng.register_connector(MockTotals::new(Platform::Twitch, count(1)));
        assert_eq!(total(&eng, "twitch", "followers").unwrap().value, Some(7));
    }
}
