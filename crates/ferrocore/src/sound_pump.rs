//! Captured sound on its way to the mixer, on a thread of its own.
//!
//! A microphone, a screen's sound, a file's sound and sound handed in from outside each leave
//! their pieces in a small queue. The frame loop used to take them out of it, once a frame, and
//! it stalls (a GPU wait of 15 to 30 ms, a busy second): the pieces then reached the mixer late,
//! their start was cut off and the mixer made itself wait longer for good ("sound came late").
//! This thread takes them out every few milliseconds whatever the frame loop does, runs the same
//! steps on them (the offset filter of a device, the Video Delay filter's held sound) and
//! pushes them into the source's lock-free ring, which `ferrocast-audio` reads on every tick.
//! The audio thread itself stays free of locks and allocations.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::audio_thread::AudioCmd;
use crate::dcblock::DcBlock;
use crate::delay::AudioDelay;
use crate::rt::AudioProducer;

/// One piece of sound: stereo samples, interleaved, their rate, and when the first plays (the
/// engine's clock, `now_ns`).
pub type Piece = (Vec<f32>, u32, u64);

/// How often the pump looks for sound (a block of the audio thread is 21 ms).
pub(crate) const PERIOD: Duration = Duration::from_millis(4);

/// A way to take the sound a capture has made so far, from any thread, without the capture
/// itself (which stays where the engine keeps it).
#[derive(Clone)]
pub struct SoundDrain {
    key: usize,
    take: Arc<dyn Fn() -> Vec<Piece> + Send + Sync>,
}

impl std::fmt::Debug for SoundDrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundDrain").field("key", &self.key).finish_non_exhaustive()
    }
}

impl SoundDrain {
    /// Takes with `take`; `owner` is what the sound is kept in, which says whether a drain is
    /// of the same capture as another (as long as a drain is held, its owner is, so that can't
    /// be mistaken for another one made at the same address).
    pub fn new<T: ?Sized>(owner: &Arc<T>, take: impl Fn() -> Vec<Piece> + Send + Sync + 'static) -> Self {
        Self { key: Arc::as_ptr(owner).cast::<()>() as usize, take: Arc::new(take) }
    }

    /// The same for sound that is always 48 kHz stereo (what every capture makes).
    pub fn at_48k<T: ?Sized>(owner: &Arc<T>, take: impl Fn() -> Vec<(Vec<f32>, u64)> + Send + Sync + 'static) -> Self {
        Self::new(owner, move || take().into_iter().map(|(pcm, ts)| (pcm, 48_000, ts)).collect())
    }

    /// Which capture's sound it takes.
    pub fn key(&self) -> usize {
        self.key
    }

    /// The sound since the last call, oldest first.
    pub fn take(&self) -> Vec<Piece> {
        (self.take)()
    }
}

/// What the engine keeps for a source whose sound the pump takes. Dropping it (the source went,
/// or its capture was replaced) makes the pump let the source go.
pub struct SoundLink {
    id: u64,
    key: usize,
    feeds: AtomicBool,
    /// The Video Delay the pump was told of (`None`: none).
    delay_ms: Option<u32>,
    tx: mpsc::Sender<Msg>,
    _alive: Arc<()>,
}

impl std::fmt::Debug for SoundLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundLink").field("key", &self.key).finish_non_exhaustive()
    }
}

impl SoundLink {
    /// Whether this link is to the capture `drain` takes from.
    pub fn is_of(&self, drain: &SoundDrain) -> bool {
        self.key == drain.key
    }

    /// Whether the source's sound is wanted now (it is on air, or its meters are read): what
    /// isn't is taken out and dropped, so it doesn't pile up.
    pub fn set_feeds(&self, feeds: bool) {
        if self.feeds.swap(feeds, Ordering::Relaxed) != feeds {
            let _ = self.tx.send(Msg::Feeds { id: self.id, feeds });
        }
    }
}

enum Msg {
    Attach(Box<Entry>),
    Feeds {
        id: u64,
        feeds: bool,
    },
    Delay {
        id: u64,
        ms: Option<u32>,
    },
    /// A file started again or stopped: what the pump holds of the old sound goes, what's held
    /// in the Video Delay is cleared, then the mixer's own ring is cleared
    /// (`AudioCmd::FlushSource`), so none of it comes after.
    Flush(u64),
}

struct Entry {
    id: u64,
    drain: SoundDrain,
    /// A device's sound (a microphone): a steady offset is taken out first, off air too.
    device: bool,
    feeds: bool,
    alive: Weak<()>,
    dc: DcBlock,
    delay: Option<AudioDelay>,
    ring: Option<AudioProducer>,
}

/// The handle the engine's frame loop uses; cheap to clone.
#[derive(Clone, Debug)]
pub struct PumpTx(mpsc::Sender<Msg>);

impl std::fmt::Debug for Msg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Attach(e) => f.debug_tuple("Attach").field(&e.id).finish(),
            Self::Feeds { id, feeds } => f.debug_struct("Feeds").field("id", id).field("feeds", feeds).finish(),
            Self::Delay { id, ms } => f.debug_struct("Delay").field("id", id).field("ms", ms).finish(),
            Self::Flush(id) => f.debug_tuple("Flush").field(id).finish(),
        }
    }
}

impl PumpTx {
    /// Makes sure `link` is to `drain`'s capture: a new one is made (and the pump told) when it
    /// isn't. Returns true when it was made. A fresh link starts with an empty offset filter, its
    /// Video Delay (`delay_ms`, empty) and no ring: as a capture started again always did.
    pub fn link(
        &self,
        id: u64,
        link: &mut Option<SoundLink>,
        drain: SoundDrain,
        device: bool,
        feeds: bool,
        delay_ms: Option<u32>,
    ) -> bool {
        if link.as_ref().is_some_and(|l| l.is_of(&drain)) {
            self.set_delay(id, link, delay_ms);
            if let Some(l) = link.as_ref() {
                l.set_feeds(feeds);
            }
            return false;
        }
        let alive = Arc::new(());
        let key = drain.key;
        let entry = Entry {
            id,
            drain,
            device,
            feeds,
            alive: Arc::downgrade(&alive),
            dc: DcBlock::new(),
            delay: delay_ms.map(AudioDelay::new),
            ring: None,
        };
        // A pump that has stopped (the engine is closing) has nothing to take it.
        let _ = self.0.send(Msg::Attach(Box::new(entry)));
        *link = Some(SoundLink { id, key, feeds: AtomicBool::new(feeds), delay_ms, tx: self.0.clone(), _alive: alive });
        true
    }

    /// Tells the pump the Video Delay's length for the source's sound (`None`: none), when it
    /// isn't what it was told.
    pub fn set_delay(&self, id: u64, link: &mut Option<SoundLink>, ms: Option<u32>) {
        if let Some(l) = link.as_mut()
            && l.delay_ms != ms
        {
            l.delay_ms = ms;
            let _ = self.0.send(Msg::Delay { id, ms });
        }
    }

    /// The source's sound restarts (a file played again or stopped): what's on its way is dropped.
    pub fn flush(&self, id: u64) {
        let _ = self.0.send(Msg::Flush(id));
    }

    #[cfg(test)]
    pub(crate) fn test_channel() -> (Self, TestRx) {
        let (tx, rx) = mpsc::channel();
        (Self(tx), TestRx(rx))
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TestMsg {
    Attach { id: u64, feeds: bool, delay_ms: Option<u32> },
    Feeds { id: u64, feeds: bool },
    Delay { id: u64, ms: Option<u32> },
    Flush(u64),
}

#[cfg(test)]
pub(crate) struct TestRx(mpsc::Receiver<Msg>);

#[cfg(test)]
impl TestRx {
    pub(crate) fn take(&self) -> Vec<TestMsg> {
        self.0
            .try_iter()
            .map(|m| match m {
                Msg::Attach(e) => {
                    TestMsg::Attach { id: e.id, feeds: e.feeds, delay_ms: e.delay.as_ref().map(AudioDelay::delay_ms) }
                }
                Msg::Feeds { id, feeds } => TestMsg::Feeds { id, feeds },
                Msg::Delay { id, ms } => TestMsg::Delay { id, ms },
                Msg::Flush(id) => TestMsg::Flush(id),
            })
            .collect()
    }
}

#[cfg(test)]
type RingLogEntries = Vec<(u64, u64, std::time::Instant)>;

#[cfg(test)]
#[derive(Clone, Debug, Default)]
struct RingLog(Arc<std::sync::Mutex<Option<RingLogEntries>>>);

#[cfg(not(test))]
#[derive(Clone, Debug)]
struct RingLog;

impl RingLog {
    #[cfg(test)]
    fn new() -> Self {
        Self(Arc::default())
    }

    #[cfg(not(test))]
    fn new() -> Self {
        Self
    }

    #[inline]
    fn record(&self, id: u64, ts_ns: u64) {
        #[cfg(test)]
        if let Some(log) = self.0.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            log.push((id, ts_ns, std::time::Instant::now()));
        }
        #[cfg(not(test))]
        let _ = (id, ts_ns);
    }
}

/// The thread that takes the sound.
pub struct SoundPump {
    stop: Arc<AtomicBool>,
    tx: PumpTx,
    thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    ring_log: RingLog,
}

impl std::fmt::Debug for SoundPump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundPump").finish_non_exhaustive()
    }
}

impl SoundPump {
    /// Starts `ferrocast-sound` and its handle. Rings made for the sources it takes are given to
    /// the audio thread through `audio_cmd`.
    pub fn spawn(audio_cmd: mpsc::Sender<AudioCmd>) -> Result<Self, crate::AvError> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let ring_log = RingLog::new();
        let ring_log_thread = ring_log.clone();
        let thread = std::thread::Builder::new()
            .name("ferrocast-sound".into())
            .spawn(move || run(&rx, &audio_cmd, &stop_thread, &ring_log_thread))
            .map_err(|e| crate::AvError::Source(format!("the sound pump didn't start ({e})")))?;
        Ok(Self {
            stop,
            tx: PumpTx(tx),
            thread: Some(thread),
            #[cfg(test)]
            ring_log,
        })
    }

    pub fn sender(&self) -> PumpTx {
        self.tx.clone()
    }

    #[cfg(test)]
    pub(crate) fn start_ring_log(&self, capacity: usize) {
        *self.ring_log.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::with_capacity(capacity));
    }

    #[cfg(test)]
    pub(crate) fn ring_log_len(&self, id: u64) -> usize {
        self.ring_log
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |log| log.iter().filter(|(i, ..)| *i == id).count())
    }

    #[cfg(test)]
    pub(crate) fn take_ring_log(&self) -> Vec<(u64, u64, std::time::Instant)> {
        self.ring_log.0.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default()
    }

    /// Stops and joins the thread.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for SoundPump {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn wait_period() {
    #[cfg(target_os = "macos")]
    {
        let ns = u64::try_from(PERIOD.as_nanos()).unwrap_or(u64::MAX);
        crate::apple::wait_until_ns(crate::apple::host_ns().saturating_add(ns));
    }
    #[cfg(not(target_os = "macos"))]
    crate::sleep_precise(PERIOD);
}

fn run(rx: &mpsc::Receiver<Msg>, audio_cmd: &mpsc::Sender<AudioCmd>, stop: &AtomicBool, ring_log: &RingLog) {
    crate::engine::raise_this_thread();
    let mut entries: Vec<Entry> = Vec::new();
    while !stop.load(Ordering::Acquire) {
        let disconnected = loop {
            match rx.try_recv() {
                Ok(msg) => handle(msg, &mut entries, audio_cmd),
                Err(TryRecvError::Empty) => break false,
                Err(TryRecvError::Disconnected) => break true,
            }
        };
        if disconnected {
            break;
        }
        // A source that is gone (or whose capture was replaced) is let go.
        let_go(take_where(&mut entries, |e| e.alive.strong_count() == 0));
        for e in &mut entries {
            pass(e, audio_cmd, ring_log);
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        wait_period();
    }
    let_go(take_where(&mut entries, |e| e.alive.strong_count() == 0));
}

fn handle(msg: Msg, entries: &mut Vec<Entry>, audio_cmd: &mpsc::Sender<AudioCmd>) {
    match msg {
        Msg::Attach(entry) => {
            // The same source's earlier capture goes, with its ring producer: the new one makes
            // its own, which replaces the mixer's.
            let old = take_where(entries, |e| e.id == entry.id);
            entries.push(*entry);
            let_go(old);
        }
        Msg::Feeds { id, feeds } => {
            if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
                e.feeds = feeds;
            }
        }
        Msg::Delay { id, ms } => {
            if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
                match (ms, &mut e.delay) {
                    // Changed in place: what is held keeps coming.
                    (Some(ms), Some(d)) => d.set_delay(ms),
                    (Some(ms), None) => e.delay = Some(AudioDelay::new(ms)),
                    (None, _) => e.delay = None,
                }
            }
        }
        Msg::Flush(id) => {
            if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
                if e.alive.strong_count() > 0 {
                    drop(e.drain.take());
                }
                if let Some(d) = &mut e.delay {
                    d.clear();
                }
            }
            let _ = audio_cmd.send(AudioCmd::FlushSource(id));
        }
    }
}

/// Takes out the entries `pick` says.
fn take_where(entries: &mut Vec<Entry>, pick: impl Fn(&Entry) -> bool) -> Vec<Entry> {
    let (out, keep): (Vec<Entry>, Vec<Entry>) = std::mem::take(entries).into_iter().partition(|e| pick(e));
    *entries = keep;
    out
}

/// Drops `gone` on a thread of its own (`ferrocast-sound-drop`) so the pump thread never waits
/// on a capture's teardown or thread join.
pub(crate) fn drop_off_thread<T: Send + 'static>(gone: T) {
    if let Err(e) = std::thread::Builder::new().name("ferrocast-sound-drop".into()).spawn(move || drop(gone)) {
        tracing::warn!(error = %e, "couldn't let a sound go off the pump's thread");
    }
}

/// Lets the entries go on a thread of their own: what one holds may be the last reference to a
/// file's player or a restarting sound, whose drop waits for its own threads, and every other
/// source's sound would wait with it.
fn let_go(gone: Vec<Entry>) {
    if gone.is_empty() {
        return;
    }
    drop_off_thread(gone);
}

/// One look at a source: what came is made ready and put in its ring.
fn pass(e: &mut Entry, audio_cmd: &mpsc::Sender<AudioCmd>, ring_log: &RingLog) {
    if e.alive.strong_count() == 0 {
        return;
    }
    let pieces = e.drain.take();
    if e.alive.strong_count() == 0 {
        return;
    }
    if !e.feeds
        && let Some(d) = &mut e.delay
    {
        // Off air its sound isn't taken in: what's held mustn't come back later.
        d.clear();
    }
    for (mut pcm, rate, ts) in pieces {
        if e.device {
            e.dc.process(&mut pcm, 2, 48_000);
        }
        if e.feeds && crate::engine::forward_audio(e.id, &mut e.ring, audio_cmd, &pcm, 2, rate, ts, e.delay.as_mut()) {
            ring_log.record(e.id, ts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !ok() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A queue and a drain on it, as a capture's.
    type Queue = Arc<Mutex<Vec<(Vec<f32>, u64)>>>;

    fn queue() -> (Queue, SoundDrain) {
        let q: Queue = Arc::default();
        let d = {
            let q2 = q.clone();
            SoundDrain::at_48k(&q, move || std::mem::take(&mut *q2.lock().unwrap_or_else(|e| e.into_inner())))
        };
        (q, d)
    }

    /// What reaches the audio thread's ring: collects the consumer the pump sends.
    fn collect(rx: &mpsc::Receiver<AudioCmd>, ring: &mut Option<crate::rt::AudioConsumer>) -> Vec<f32> {
        while let Ok(cmd) = rx.try_recv() {
            if let AudioCmd::AttachRing { consumer, .. } = cmd {
                *ring = Some(consumer);
            }
        }
        let mut out = Vec::new();
        if let Some(c) = ring {
            let mut buf = vec![0.0f32; 48_000 * 2];
            while let Ok(p) = c.pop_into(&mut buf) {
                out.extend_from_slice(&buf[..p.samples()]);
            }
        }
        out
    }

    #[test]
    fn a_pieces_reach_the_ring_whole_and_in_order_with_no_frame_loop() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let (q, drain) = queue();
        let mut link = None;
        assert!(pump.sender().link(7, &mut link, drain, false, true, None));
        let mut got = Vec::new();
        let mut ring = None;
        let mut sent = 0usize;
        // Pieces of 10 ms, as a device sends them; nothing here ever calls the engine.
        for k in 0..60u64 {
            let pcm: Vec<f32> = (0..480).flat_map(|i| [(k * 480 + i + 1) as f32 * 1e-6; 2]).collect();
            q.lock().unwrap_or_else(|e| e.into_inner()).push((pcm, 1_000_000_000 + k * 10_000_000));
            sent += 480 * 2;
            std::thread::sleep(Duration::from_millis(3));
            got.extend(collect(&cmd_rx, &mut ring));
        }
        wait_until("all the sound in the ring", || {
            got.extend(collect(&cmd_rx, &mut ring));
            got.len() >= sent
        });
        assert_eq!(got.len(), sent, "no frame lost or repeated");
        let steps = got.chunks(2).collect::<Vec<_>>();
        assert!(steps.windows(2).all(|w| (0.5e-6..1.5e-6).contains(&(w[1][0] - w[0][0]))), "in order, none missing");
    }

    #[test]
    fn a_device_has_its_steady_offset_taken_out_but_other_sound_is_left_alone() {
        for (device, offset_left) in [(true, false), (false, true)] {
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
            let (q, drain) = queue();
            let mut link = None;
            pump.sender().link(1, &mut link, drain, device, true, None);
            for k in 0..100u64 {
                q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.1; 960], k * 10_000_000));
            }
            let mut ring = None;
            let mut got = Vec::new();
            wait_until("the sound", || {
                got.extend(collect(&cmd_rx, &mut ring));
                got.len() >= 100 * 960
            });
            let last = got[got.len() - 1];
            assert_eq!(last.abs() > 0.05, offset_left, "device {device}: the last sample is {last}");
        }
    }

    #[test]
    fn what_is_not_wanted_is_taken_out_and_dropped_and_nothing_reaches_the_mixer() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let (q, drain) = queue();
        let mut link = None;
        pump.sender().link(1, &mut link, drain, false, false, None);
        q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.5; 960], 0));
        wait_until("the queue to be emptied", || q.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        std::thread::sleep(Duration::from_millis(20));
        assert!(cmd_rx.try_recv().is_err(), "nothing is attached for a source that isn't heard");
    }

    #[test]
    fn a_source_that_goes_is_let_go_and_a_new_capture_replaces_the_old_one() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let (q_old, d_old) = queue();
        let mut link = None;
        let tx = pump.sender();
        assert!(tx.link(3, &mut link, d_old.clone(), false, true, None));
        assert!(!tx.link(3, &mut link, d_old, false, true, None), "the same capture keeps its link");
        let (q_new, d_new) = queue();
        assert!(tx.link(3, &mut link, d_new, false, true, None), "another capture gets a new one");
        // The old capture's sound is no longer taken; the new one's is.
        q_old.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.2; 960], 0));
        q_new.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.3; 960], 0));
        let mut ring = None;
        let mut got = Vec::new();
        wait_until("the new capture's sound", || {
            got.extend(collect(&cmd_rx, &mut ring));
            !got.is_empty()
        });
        assert!(got.iter().all(|v| (*v - 0.3).abs() < 1e-6), "only the new capture's sound");
        assert_eq!(q_old.lock().unwrap_or_else(|e| e.into_inner()).len(), 1, "the old one is left alone");
        drop(link);
        // Gone: its sound is not taken any more.
        std::thread::sleep(Duration::from_millis(20));
        q_new.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.3; 960], 0));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(q_new.lock().unwrap_or_else(|e| e.into_inner()).len(), 1, "a source that went isn't taken from");
    }

    /// While a microphone is off air its sound is dropped, but the offset filter keeps following
    /// it: when it comes back on air a steady offset is silent at once, not a step the size of
    /// the offset (CodeRabbit).
    #[test]
    fn the_offset_filter_keeps_up_while_a_device_is_off_air() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let (q, drain) = queue();
        let mut link = None;
        pump.sender().link(1, &mut link, drain, true, false, None);
        // A second of a steady 0.1, off air: all of it taken out and dropped.
        for k in 0..100u64 {
            q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.1; 960], k * 10_000_000));
        }
        wait_until("the queue to be emptied", || q.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        // Park the pump inside a later source's drain: it is then between `pass(1)` ticks, so the
        // off-air sound is all dealt with and the next tick takes the messages before the queue.
        // (Without this, the new piece could be taken by a tick that started before `set_feeds`
        // was seen, and be dropped as off air, which is right for it but not what is tested.)
        let mut gate_link = None;
        let (entered_rx, go_tx, _armed) = gate(&pump.sender(), 99, &mut gate_link);
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        assert!(cmd_rx.try_recv().is_err(), "off air: nothing is sent");
        link.as_ref().unwrap_or_else(|| panic!("no link")).set_feeds(true);
        q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.1; 960], 2_000_000_000));
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        let mut ring = None;
        let mut got = Vec::new();
        wait_until("the first sound heard", || {
            got.extend(collect(&cmd_rx, &mut ring));
            !got.is_empty()
        });
        assert!(got[0].abs() < 0.01, "silent at once, not a step of the offset: {}", got[0]);
    }

    #[test]
    fn a_video_delay_holds_the_sound_back_and_is_told_again_only_when_it_changes() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let (q, drain) = queue();
        let (tx, mut link) = (pump.sender(), None);
        tx.link(1, &mut link, drain, false, true, None);
        tx.set_delay(1, &mut link, Some(100));
        // Told to the pump before the sound arrives: the pump is parked in a later source's
        // drain, so it has taken both messages (in order) and is between ticks.
        let mut gate_link = None;
        let (entered_rx, go_tx, _armed) = gate(&tx, 99, &mut gate_link);
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        for k in 0..30u64 {
            q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.5; 960], k * 10_000_000));
        }
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        let mut ring = None;
        let mut got = Vec::new();
        wait_until("all of it", || {
            got.extend(collect(&cmd_rx, &mut ring));
            got.len() >= 30 * 960
        });
        let held = 100 * 48 * 2;
        assert!(got[..held - 200].iter().all(|v| v.abs() < 1e-6), "the first 100 ms is silence");
        assert!(got[held + 200..].iter().any(|v| *v > 0.4), "then the sound itself");
        assert_eq!(link.as_ref().map(|l| l.delay_ms), Some(Some(100)));
        tx.set_delay(1, &mut link, Some(100));
        tx.set_delay(1, &mut link, None);
        assert_eq!(link.as_ref().map(|l| l.delay_ms), Some(None));
    }

    fn gate(
        pump: &PumpTx,
        id: u64,
        link: &mut Option<SoundLink>,
    ) -> (mpsc::Receiver<()>, mpsc::Sender<()>, Arc<AtomicBool>) {
        let armed = Arc::new(AtomicBool::new(true));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel();
        let (armed_c, entered_tx, go_rx) = (armed.clone(), Mutex::new(entered_tx), Mutex::new(go_rx));
        let drain = SoundDrain::at_48k(&armed, move || {
            if armed_c.swap(false, Ordering::AcqRel) {
                if let Ok(tx) = entered_tx.lock() {
                    let _ = tx.send(());
                }
                if let Ok(rx) = go_rx.lock() {
                    let _ = rx.recv();
                }
            }
            Vec::new()
        });
        pump.link(id, link, drain, false, false, None);
        (entered_rx, go_tx, armed)
    }

    #[test]
    fn a_flush_drops_what_the_pump_still_holds_then_clears_the_mixers_ring() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        // A capture whose sound is only taken when asked, like a file's.
        let (q, drain) = queue();
        let (tx, mut link) = (pump.sender(), None);
        tx.link(5, &mut link, drain, false, true, None);
        tx.set_delay(5, &mut link, Some(100));
        let mut gate_link = None;
        let (entered_rx, go_tx, armed) = gate(&tx, 99, &mut gate_link);
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));

        // Feed pre-flush audio through the 100 ms delay so AudioDelay holds 0.9 inside its ring.
        for k in 0..12u64 {
            q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.9; 960], k * 10_000_000));
        }
        armed.store(true, Ordering::Release);
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        let mut ring = None;
        let pre = collect(&cmd_rx, &mut ring);
        assert!(ring.is_some(), "the ring was attached before flush");
        assert!(pre.iter().any(|v| (*v - 0.9).abs() < 1e-6), "pre-flush sound entered the delay and ring");

        // Push a pre-flush piece into `q` while the pump is paused, then flush before the next pass.
        q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.8; 960], 150_000_000));
        tx.flush(5);
        armed.store(true, Ordering::Release);
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));

        let flushed = cmd_rx.try_iter().find(|c| matches!(c, AudioCmd::FlushSource(5)));
        assert!(flushed.is_some(), "expected AudioCmd::FlushSource(5)");
        assert!(q.lock().unwrap_or_else(|e| e.into_inner()).is_empty(), "flush must drop queued sound");
        assert!(collect(&cmd_rx, &mut ring).is_empty(), "pre-flush audio must not reach the ring");

        // Post-flush audio must push out 100 ms of freshly cleared silence, never the old 0.9 or 0.8.
        for k in 0..15u64 {
            q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.25; 960], 200_000_000 + k * 10_000_000));
        }
        armed.store(true, Ordering::Release);
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        drop(go_tx);

        let got = collect(&cmd_rx, &mut ring);
        assert_eq!(got.len(), 15 * 960, "all post-flush audio arrived");
        let held = 100 * 48 * 2;
        assert!(got[..held - 200].iter().all(|v| v.abs() < 1e-6), "held delay was cleared by flush");
        assert!(got[held + 200..].iter().all(|v| (*v - 0.25).abs() < 1e-6), "only post-flush audio plays");
    }

    #[test]
    fn a_new_link_applies_its_delay_before_the_first_piece_leaves() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let (q, drain) = queue();
        let tx = pump.sender();
        let mut gate_link = None;
        let (entered_rx, go_tx, armed) = gate(&tx, 99, &mut gate_link);
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));

        // Audio is already waiting in `q` when the delayed source is linked.
        for k in 0..12u64 {
            q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.5; 960], k * 10_000_000));
        }
        let mut link = None;
        tx.link(1, &mut link, drain, false, true, Some(100));
        // Tick 1 handles Attach(1) before blocking in pass(99); tick 2 runs pass(1) with the delay.
        for _ in 0..2 {
            armed.store(true, Ordering::Release);
            go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
            entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        }
        drop(go_tx);

        let mut ring = None;
        let got = collect(&cmd_rx, &mut ring);
        assert_eq!(got.len(), 12 * 960);
        let held = 100 * 48 * 2;
        assert!(got[..held - 200].iter().all(|v| v.abs() < 1e-6), "first chunk must start delayed");
        assert!(got[held + 200..].iter().all(|v| (*v - 0.5).abs() < 1e-6));
    }

    #[test]
    fn a_flush_before_allowing_feed_drops_queued_and_delayed_sound_first() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let (q, drain) = queue();
        let (tx, mut link) = (pump.sender(), None);
        tx.link(1, &mut link, drain.clone(), false, false, None);
        let mut gate_link = None;
        let (entered_rx, go_tx, armed) = gate(&tx, 99, &mut gate_link);
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));

        // Pre-restart piece in `q`; flush is queued right before `link(..., feeds=true, Some(100))`.
        q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.8; 960], 0));
        tx.flush(1);
        tx.link(1, &mut link, drain, false, true, Some(100));
        armed.store(true, Ordering::Release);
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));

        assert!(cmd_rx.try_iter().any(|c| matches!(c, AudioCmd::FlushSource(1))));
        let mut ring = None;
        assert!(collect(&cmd_rx, &mut ring).is_empty(), "pre-restart sound must be dropped before feeding");

        for k in 0..12u64 {
            q.lock().unwrap_or_else(|e| e.into_inner()).push((vec![0.25; 960], 100_000_000 + k * 10_000_000));
        }
        armed.store(true, Ordering::Release);
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        drop(go_tx);

        let got = collect(&cmd_rx, &mut ring);
        assert_eq!(got.len(), 12 * 960);
        let held = 100 * 48 * 2;
        assert!(got[..held - 200].iter().all(|v| v.abs() < 1e-6), "delay applied before post-flush audio");
        assert!(got[held + 200..].iter().all(|v| (*v - 0.25).abs() < 1e-6));
    }

    #[test]
    fn in_flight_removed_source_does_not_drain_after_link_drop() {
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let pump = SoundPump::spawn(cmd_tx).unwrap_or_else(|e| panic!("{e}"));
        let tx = pump.sender();
        let mut gate_link = None;
        let (entered_rx, go_tx, armed) = gate(&tx, 99, &mut gate_link);
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));

        let drained = Arc::new(AtomicBool::new(false));
        let drained_c = drained.clone();
        let owner = Arc::new(());
        let drain = SoundDrain::at_48k(&owner, move || {
            drained_c.store(true, Ordering::Release);
            Vec::new()
        });
        let mut link = None;
        tx.link(1, &mut link, drain, false, true, None);

        // Advance one tick so `Attach(1)` is queued into `entries` behind `99`, then pause inside `pass(99)`.
        armed.store(true, Ordering::Release);
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        assert!(!drained.load(Ordering::Acquire));

        // Remove source 1's link while the pump is mid-tick in `pass(99)` before reaching `pass(1)`.
        drop(link);
        armed.store(true, Ordering::Release);
        go_tx.send(()).unwrap_or_else(|e| panic!("{e}"));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap_or_else(|e| panic!("{e}"));
        drop(go_tx);

        assert!(!drained.load(Ordering::Acquire), "a source whose link dropped mid-tick must not drain");
    }
}
