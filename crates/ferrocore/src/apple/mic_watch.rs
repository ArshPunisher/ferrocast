//! Which microphones are connected, by CoreAudio's own word for it.
//!
//! A microphone opened through CoreAudio (an AUHAL unit of its own) is not tied to any other
//! capture: a camera that drops, or the device list being rebuilt when an iPhone's camera
//! reconnects, leave it running. What CoreAudio does tell us is `kAudioHardwarePropertyDevices`,
//! the list of devices, changing. This module listens to it and, when it changes, looks at only
//! what matters: an open microphone whose device is no longer in the list is marked lost (the
//! watchdog is woken and starts it again), and a device that appeared is reported as connected
//! (the watchdog is woken for the microphones waiting for it). The ones still there are left alone.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait};

/// What an open microphone shares with the watch.
#[derive(Debug)]
pub(crate) struct Open {
    id: u64,
    pub uid: String,
    /// Its device is not in CoreAudio's list any more.
    pub lost: AtomicBool,
}

impl Open {
    fn new(uid: &str) -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            uid: uid.to_string(),
            lost: AtomicBool::new(false),
        })
    }
}

static OPEN: Mutex<Vec<Weak<Open>>> = Mutex::new(Vec::new());
static WAKE: OnceLock<Sender<()>> = OnceLock::new();

/// Registers an open microphone (and starts listening to the device list the first time).
pub(crate) fn register(uid: &str) -> Arc<Open> {
    ensure_listener();
    let open = Open::new(uid);
    if let Ok(mut all) = OPEN.lock() {
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&open));
    }
    open
}

/// Result of scanning CoreAudio's input device list once.
#[derive(Debug, PartialEq, Eq)]
enum ScanIds {
    /// Enumerating the device list itself failed.
    ListError,
    /// Enumerating succeeded; `unreadable` devices lacked a readable UID.
    Ok { readable: HashSet<String>, unreadable: usize },
}

/// Extracts readable device UIDs and counts unreadable entries from CoreAudio's input device list.
fn scan_ids<E, DE>(devices: Result<impl Iterator<Item = Result<String, DE>>, E>) -> ScanIds {
    let Ok(devices) = devices else {
        return ScanIds::ListError;
    };
    let mut readable = HashSet::new();
    let mut unreadable = 0usize;
    for res in devices {
        match res.ok().and_then(|id| {
            let (_, uid) = id.split_once(':')?;
            (!uid.is_empty()).then(|| uid.to_string())
        }) {
            Some(uid) => {
                readable.insert(uid);
            }
            None => unreadable += 1,
        }
    }
    ScanIds::Ok { readable, unreadable }
}

/// Extracts unique device ids from CoreAudio input device id strings; None when enumerating or
/// reading any device's UID failed.
#[cfg(test)]
fn parse_ids<E, DE>(devices: Result<impl Iterator<Item = Result<String, DE>>, E>) -> Option<HashSet<String>> {
    match scan_ids(devices) {
        ScanIds::Ok { readable, unreadable: 0 } => Some(readable),
        ScanIds::ListError | ScanIds::Ok { .. } => None,
    }
}

/// Reads CoreAudio's input devices now.
fn present() -> ScanIds {
    scan_ids(cpal::default_host().input_devices().map(|ds| ds.map(|d| d.id().map(|i| i.to_string()))))
}

/// The open microphones whose device is not in `present`.
#[cfg(test)]
pub(crate) fn absent(open: &[Arc<Open>], present: &HashSet<String>) -> Vec<Arc<Open>> {
    open.iter().filter(|o| !present.contains(&o.uid)).cloned().collect()
}

/// Marks the open microphones whose device is not in `present` as lost; returns the ids newly lost.
/// (Split from the listener so it can be tested without CoreAudio.)
pub(crate) fn mark_lost(open: &[Arc<Open>], present: &HashSet<String>) -> Vec<String> {
    let mut lost = Vec::new();
    for o in open {
        if !present.contains(&o.uid) && !o.lost.swap(true, Ordering::AcqRel) {
            lost.push(o.uid.clone());
        }
    }
    lost
}

/// How long to wait before looking a second time at a device that seems to have gone.
const CONFIRM_AFTER: Duration = Duration::from_millis(400);
/// Cap on backoff when retrying a failed confirmation read.
const CONFIRM_RETRY_MAX: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct WatchState {
    before: HashSet<String>,
    /// Total input devices (readable + unreadable) in the scan when each UID was last seen.
    seen_total: HashMap<String, usize>,
    /// Open microphone instances (by `Open::id`) awaiting a confirming omission.
    pending: HashSet<u64>,
    retries: u32,
}

impl WatchState {
    #[cfg(test)]
    fn new(before: HashSet<String>) -> Self {
        let total = before.len();
        let seen_total = before.iter().map(|uid| (uid.clone(), total)).collect();
        Self { before, seen_total, ..Self::default() }
    }
}

fn retry_backoff(retries: u32) -> Duration {
    CONFIRM_AFTER.saturating_mul(1u32 << retries.min(4)).min(CONFIRM_RETRY_MAX)
}

fn on_list_changed(state: &mut WatchState) -> Option<Duration> {
    on_list_changed_step(
        state,
        || OPEN.lock().map(|all| all.iter().filter_map(Weak::upgrade).collect()).unwrap_or_default(),
        || std::thread::sleep(CONFIRM_AFTER),
        present,
        super::camera::record_connected,
        crate::engine::wake_watchdog,
    )
}

#[cfg(test)]
fn on_list_changed_devices<E, DE, I>(
    state: &mut WatchState,
    open_now: impl FnOnce() -> Vec<Arc<Open>>,
    wait: impl FnOnce(),
    mut devices: impl FnMut() -> Result<I, E>,
    on_connected: impl FnMut(&str),
    on_lost: impl FnMut(),
) -> Option<Duration>
where
    I: Iterator<Item = Result<String, DE>>,
{
    on_list_changed_step(state, open_now, wait, || scan_ids(devices()), on_connected, on_lost)
}

#[cfg(test)]
fn on_list_changed_with(
    state: &mut WatchState,
    open_now: impl FnOnce() -> Vec<Arc<Open>>,
    wait: impl FnOnce(),
    mut look: impl FnMut() -> Option<HashSet<String>>,
    on_connected: impl FnMut(&str),
    on_lost: impl FnMut(),
) -> Option<Duration> {
    on_list_changed_step(
        state,
        open_now,
        wait,
        || match look() {
            Some(ids) => ScanIds::Ok { readable: ids, unreadable: 0 },
            None => ScanIds::ListError,
        },
        on_connected,
        on_lost,
    )
}

/// Whether a scan (`readable`, `unreadable`) counts as omitting `uid`: only when every device
/// could be read, or when the total device count fell below the count when `uid` was last seen.
fn omits_uid(uid: &str, readable: &HashSet<String>, unreadable: usize, seen_total: &HashMap<String, usize>) -> bool {
    if readable.contains(uid) {
        return false;
    }
    if unreadable == 0 {
        return true;
    }
    let total = readable.len() + unreadable;
    seen_total.get(uid).is_some_and(|&seen| total < seen)
}

fn on_list_changed_step(
    state: &mut WatchState,
    open_now: impl FnOnce() -> Vec<Arc<Open>>,
    wait: impl FnOnce(),
    mut look: impl FnMut() -> ScanIds,
    mut on_connected: impl FnMut(&str),
    mut on_lost: impl FnMut(),
) -> Option<Duration> {
    let open = open_now();
    state.pending.retain(|id| open.iter().any(|o| o.id == *id && !o.lost.load(Ordering::Acquire)));

    // A list that couldn't be had says nothing: preserve any pending removal and retry with backoff.
    let (now_readable, now_unreadable) = match look() {
        ScanIds::Ok { readable, unreadable } => (readable, unreadable),
        ScanIds::ListError => {
            if state.pending.is_empty() {
                state.retries = 0;
                return None;
            }
            let delay = retry_backoff(state.retries);
            state.retries = state.retries.saturating_add(1);
            return Some(delay);
        }
    };

    let live_open: Vec<Arc<Open>> = open.into_iter().filter(|o| !o.lost.load(Ordering::Acquire)).collect();
    for o in &live_open {
        if now_readable.contains(&o.uid) {
            state.pending.remove(&o.id);
        }
    }

    let omitted: Vec<Arc<Open>> = live_open
        .iter()
        .filter(|o| omits_uid(&o.uid, &now_readable, now_unreadable, &state.seen_total))
        .cloned()
        .collect();
    let (confirmed_missing, fresh_missing): (Vec<Arc<Open>>, Vec<Arc<Open>>) =
        omitted.into_iter().partition(|o| state.pending.contains(&o.id));

    for o in &confirmed_missing {
        state.pending.remove(&o.id);
    }
    let confirmed_lost = mark_lost(&confirmed_missing, &now_readable);
    if !confirmed_lost.is_empty() {
        for uid in &confirmed_lost {
            state.before.remove(uid);
            state.seen_total.remove(uid);
        }
        tracing::warn!(devices = ?confirmed_lost, "a microphone's device left CoreAudio's list");
        on_lost();
    }

    let mut lost = Vec::new();
    let (latest_readable, latest_unreadable, next_retry) = if !fresh_missing.is_empty() {
        // The list is rebuilt in steps (a camera coming back rebuilds it): a microphone is lost
        // only when it is still omitted on a second look.
        wait();
        match look() {
            ScanIds::Ok { readable: again, unreadable: again_unreadable } => {
                for o in &live_open {
                    if again.contains(&o.uid) {
                        state.pending.remove(&o.id);
                    }
                }
                let pending_still: Vec<Arc<Open>> = live_open
                    .iter()
                    .filter(|o| {
                        state.pending.contains(&o.id) && omits_uid(&o.uid, &again, again_unreadable, &state.seen_total)
                    })
                    .cloned()
                    .collect();
                for o in &pending_still {
                    state.pending.remove(&o.id);
                }
                lost.extend(mark_lost(&pending_still, &again));

                for o in &fresh_missing {
                    if again.contains(&o.uid) {
                        continue;
                    }
                    if omits_uid(&o.uid, &again, again_unreadable, &state.seen_total) {
                        if !o.lost.swap(true, Ordering::AcqRel) {
                            lost.push(o.uid.clone());
                        }
                    } else {
                        state.pending.insert(o.id);
                    }
                }
                let unverified = live_open.iter().any(|o| !o.lost.load(Ordering::Acquire) && !again.contains(&o.uid));
                if !state.pending.is_empty() || unverified {
                    let delay = retry_backoff(0);
                    state.retries = 1;
                    (again, again_unreadable, Some(delay))
                } else {
                    state.retries = 0;
                    (again, again_unreadable, None)
                }
            }
            ScanIds::ListError => {
                for o in &fresh_missing {
                    state.pending.insert(o.id);
                }
                let delay = retry_backoff(0);
                state.retries = 1;
                (now_readable, now_unreadable, Some(delay))
            }
        }
    } else if !state.pending.is_empty()
        || live_open.iter().any(|o| !o.lost.load(Ordering::Acquire) && !now_readable.contains(&o.uid))
    {
        let delay = retry_backoff(state.retries);
        state.retries = state.retries.saturating_add(1);
        (now_readable, now_unreadable, Some(delay))
    } else {
        state.retries = 0;
        (now_readable, now_unreadable, None)
    };

    let latest_total = latest_readable.len() + latest_unreadable;
    let added: Vec<String> = latest_readable.difference(&state.before).cloned().collect();
    for uid in &added {
        on_connected(uid);
    }
    for uid in &latest_readable {
        state.seen_total.insert(uid.clone(), latest_total);
    }
    if latest_unreadable == 0 {
        state.before = latest_readable;
        state.seen_total.retain(|uid, _| {
            state.before.contains(uid) || live_open.iter().any(|o| state.pending.contains(&o.id) && o.uid == *uid)
        });
    } else {
        state.before.extend(latest_readable);
        for uid in &lost {
            state.before.remove(uid);
            state.seen_total.remove(uid);
        }
    }
    if !lost.is_empty() {
        tracing::warn!(devices = ?lost, "a microphone's device left CoreAudio's list");
        on_lost();
    }
    next_retry
}

fn ensure_listener() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<()>();
        let _ = WAKE.set(tx);
        let started = std::thread::Builder::new().name("ferrocast-mic-watch".into()).spawn(move || {
            let mut state = WatchState::default();
            if let ScanIds::Ok { readable, unreadable } = present() {
                let total = readable.len() + unreadable;
                for uid in &readable {
                    state.seen_total.insert(uid.clone(), total);
                }
                state.before = readable;
            }
            let mut retry_in: Option<Duration> = None;
            loop {
                match retry_in {
                    Some(delay) => match rx.recv_timeout(delay) {
                        Ok(()) => {
                            // A rebuilt list sends several changes; one look after they have settled.
                            std::thread::sleep(Duration::from_millis(60));
                            while rx.try_recv().is_ok() {}
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    },
                    None => {
                        if rx.recv().is_err() {
                            break;
                        }
                        // A rebuilt list sends several changes; one look after they have settled.
                        std::thread::sleep(Duration::from_millis(60));
                        while rx.try_recv().is_ok() {}
                    }
                }
                retry_in = on_list_changed(&mut state);
            }
        });
        if started.is_err() {
            return;
        }
        let address = PropertyAddress { selector: HARDWARE_DEVICES, scope: SCOPE_GLOBAL, element: ELEMENT_MAIN };
        // SAFETY: a documented CoreAudio call; `listener` is a plain function and the client data
        // is unused (null). The registration lives as long as the process.
        let status = unsafe { AudioObjectAddPropertyListener(SYSTEM_OBJECT, &address, listener, std::ptr::null_mut()) };
        if status != 0 {
            tracing::warn!(status, "couldn't listen to CoreAudio's device list; microphones are found by the timer");
        }
    });
}

/// Called by CoreAudio on one of its own threads: it only passes the word on.
extern "C" fn listener(_: u32, _: u32, _: *const PropertyAddress, _: *mut c_void) -> i32 {
    if let Some(tx) = WAKE.get() {
        let _ = tx.send(());
    }
    0
}

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

const SYSTEM_OBJECT: u32 = 1;
const HARDWARE_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const ELEMENT_MAIN: u32 = 0;

type Listener = extern "C" fn(u32, u32, *const PropertyAddress, *mut c_void) -> i32;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectAddPropertyListener(
        object: u32,
        address: *const PropertyAddress,
        listener: Listener,
        client_data: *mut c_void,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(uid: &str) -> Arc<Open> {
        Open::new(uid)
    }

    /// A camera dropping or an iPhone's camera coming back rebuilds the device list; the
    /// microphones still in it are not touched, and one that left is lost once, and only it.
    #[test]
    fn only_the_microphone_that_left_the_list_is_lost_and_only_once() {
        let (a, b) = (open("usb-a"), open("usb-b"));
        let both = [a.clone(), b.clone()];
        let all: HashSet<String> = ["usb-a", "usb-b", "iphone"].map(String::from).into();
        assert!(mark_lost(&both, &all).is_empty(), "nothing left: nothing is lost");
        let without_b: HashSet<String> = ["usb-a", "iphone"].map(String::from).into();
        assert_eq!(mark_lost(&both, &without_b), vec!["usb-b".to_string()]);
        assert!(!a.lost.load(Ordering::Acquire) && b.lost.load(Ordering::Acquire));
        assert!(mark_lost(&both, &without_b).is_empty(), "said once");
        // What `absent` says is what a second look then confirms or not.
        let c = open("usb-c");
        let three = [a.clone(), c.clone()];
        let seen: HashSet<String> = ["usb-a"].map(String::from).into();
        let gone: Vec<String> = absent(&three, &seen).iter().map(|o| o.uid.clone()).collect();
        assert_eq!(gone, vec!["usb-c".to_string()]);
        let back: HashSet<String> = ["usb-a", "usb-c"].map(String::from).into();
        assert!(absent(&absent(&three, &seen), &back).is_empty(), "back at the second look: not lost");
        assert!(!c.lost.load(Ordering::Acquire));
    }

    #[test]
    fn empty_input_list_is_present_while_error_or_unreadable_uid_is_none() {
        assert_eq!(parse_ids::<(), ()>(Ok(std::iter::empty::<Result<String, ()>>())), Some(HashSet::new()));
        assert_eq!(parse_ids::<(), ()>(Err::<std::iter::Empty<Result<String, ()>>, _>(())), None);
        assert_eq!(
            parse_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:usb-a".to_string())].into_iter())),
            Some(["usb-a".to_string()].into())
        );
        assert_eq!(
            parse_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:usb-a".to_string()), Err(())].into_iter())),
            None,
            "a device whose uid cannot be read must invalidate partial omission"
        );
        assert_eq!(
            parse_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:".to_string())].into_iter())),
            None,
            "an empty uid cannot confirm removal"
        );
    }

    #[test]
    fn the_only_mic_is_unplugged_then_plugged_in_again() {
        use std::collections::VecDeque;

        let mic = open("usb-a");
        let mut state = WatchState::new(["usb-a"].map(String::from).into());
        let mut looks = VecDeque::from([
            parse_ids::<(), ()>(Ok(std::iter::empty::<Result<String, ()>>())),
            parse_ids::<(), ()>(Ok(std::iter::empty::<Result<String, ()>>())),
            parse_ids::<(), ()>(Err::<std::iter::Empty<Result<String, ()>>, _>(())),
            parse_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:usb-a".to_string())].into_iter())),
        ]);
        let mut connected = Vec::new();
        let mut woke = 0usize;

        assert_eq!(
            on_list_changed_with(
                &mut state,
                || vec![mic.clone()],
                || {},
                || looks.pop_front().flatten(),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        assert!(mic.lost.load(Ordering::Acquire), "only mic unplugged must be marked lost");
        assert_eq!(woke, 1);
        assert!(state.before.is_empty(), "*before must clear to empty list");
        assert!(connected.is_empty());

        // An error enumerating devices leaves *before alone and touches nothing.
        assert_eq!(
            on_list_changed_with(
                &mut state,
                Vec::new,
                || {},
                || looks.pop_front().flatten(),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        assert_eq!(woke, 1);
        assert!(state.before.is_empty());
        assert!(connected.is_empty());

        // Plugged back in: detected as newly added against the empty *before.
        let replugged = open("usb-a");
        assert_eq!(
            on_list_changed_with(
                &mut state,
                || vec![replugged.clone()],
                || {},
                || looks.pop_front().flatten(),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        assert_eq!(connected, vec!["usb-a".to_string()]);
        assert_eq!(state.before, ["usb-a".to_string()].into());
        assert!(!replugged.lost.load(Ordering::Acquire));
    }

    #[test]
    fn a_device_returning_during_the_wait_is_not_lost_and_uses_newer_list() {
        use std::collections::VecDeque;

        let mic = open("usb-a");
        let mut state = WatchState::new(["usb-a"].map(String::from).into());
        let mut looks: VecDeque<Option<HashSet<String>>> =
            VecDeque::from([Some(HashSet::new()), Some(["usb-a", "usb-b"].map(String::from).into())]);
        let mut connected = Vec::new();
        let mut woke = 0usize;

        assert_eq!(
            on_list_changed_with(
                &mut state,
                || vec![mic.clone()],
                || {},
                || looks.pop_front().flatten(),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        assert!(!mic.lost.load(Ordering::Acquire), "returned during wait: not lost");
        assert_eq!(woke, 0);
        assert_eq!(connected, vec!["usb-b".to_string()], "added comes from the second look");
        assert_eq!(state.before, ["usb-a", "usb-b"].map(String::from).into(), "*before must keep the newer list");
    }

    #[test]
    fn failed_confirmation_keeps_pending_removal_and_retries_with_bounded_backoff() {
        use std::collections::VecDeque;

        let mic = open("usb-a");
        let mut state = WatchState::new(["usb-a"].map(String::from).into());
        let mut looks: VecDeque<Option<HashSet<String>>> =
            VecDeque::from([Some(HashSet::new()), None, None, None, Some(HashSet::new())]);
        let mut connected = Vec::new();
        let mut woke = 0usize;

        // First look sees removal, confirmation read fails: keep pending removal, do not mark lost yet.
        let d0 = on_list_changed_with(
            &mut state,
            || vec![mic.clone()],
            || {},
            || looks.pop_front().flatten(),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(d0, Some(CONFIRM_AFTER));
        assert!(!mic.lost.load(Ordering::Acquire));
        assert_eq!(woke, 0);
        assert!(state.pending.contains(&mic.id));

        // Retry reads fail: backoff grows and remains bounded.
        let d1 = on_list_changed_with(
            &mut state,
            || vec![mic.clone()],
            || {},
            || looks.pop_front().flatten(),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        let d2 = on_list_changed_with(
            &mut state,
            || vec![mic.clone()],
            || {},
            || looks.pop_front().flatten(),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(d1, Some(CONFIRM_AFTER * 2));
        assert_eq!(d2, Some(CONFIRM_AFTER * 4));
        assert_eq!(retry_backoff(100), CONFIRM_RETRY_MAX);
        assert!(!mic.lost.load(Ordering::Acquire));
        assert_eq!(woke, 0);
        assert!(state.pending.contains(&mic.id));

        // Second successful observation still omits usb-a: confirmed lost without waiting again.
        let done = on_list_changed_with(
            &mut state,
            || vec![mic.clone()],
            || panic!("already confirmed across two successful observations"),
            || looks.pop_front().flatten(),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(done, None);
        assert!(mic.lost.load(Ordering::Acquire));
        assert_eq!(woke, 1);
        assert!(state.pending.is_empty());
        assert!(connected.is_empty());
    }

    #[test]
    fn unreadable_uid_counts_as_present_and_pending_clears_when_device_returns() {
        use std::collections::VecDeque;

        let mic = open("usb-a");
        let mut state = WatchState::new(["usb-a"].map(String::from).into());
        let mut looks: VecDeque<Option<HashSet<String>>> = VecDeque::from([
            // Consecutive unreadable UID reads never trigger absence or mark lost.
            parse_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:other".to_string()), Err(())].into_iter())),
            parse_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:other".to_string()), Err(())].into_iter())),
            // Removal observed once, confirmation read has unreadable UID (None), then mic returns.
            Some(HashSet::new()),
            parse_ids::<(), ()>(Ok([Err::<String, ()>(())].into_iter())),
            Some(["usb-a"].map(String::from).into()),
        ]);
        let mut connected = Vec::new();
        let mut woke = 0usize;

        for _ in 0..2 {
            assert_eq!(
                on_list_changed_with(
                    &mut state,
                    || vec![mic.clone()],
                    || {},
                    || looks.pop_front().flatten(),
                    |uid| connected.push(uid.to_string()),
                    || woke += 1,
                ),
                None
            );
            assert!(!mic.lost.load(Ordering::Acquire));
            assert_eq!(woke, 0);
        }

        let retry = on_list_changed_with(
            &mut state,
            || vec![mic.clone()],
            || {},
            || looks.pop_front().flatten(),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(retry, Some(CONFIRM_AFTER));
        assert!(!mic.lost.load(Ordering::Acquire));
        assert!(state.pending.contains(&mic.id));

        let done = on_list_changed_with(
            &mut state,
            || vec![mic.clone()],
            || {},
            || looks.pop_front().flatten(),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(done, None);
        assert!(!mic.lost.load(Ordering::Acquire));
        assert_eq!(woke, 0);
        assert!(state.pending.is_empty());
        assert_eq!(connected, vec!["usb-a".to_string()]);
    }

    #[test]
    fn unreadable_scans_alone_never_confirm_loss_and_still_report_new_devices() {
        use std::collections::VecDeque;

        let mic = open("usb-a");
        let mut state = WatchState::new(["usb-a", "other"].map(String::from).into());
        let mut reads: VecDeque<Result<Vec<Result<String, ()>>, ()>> = VecDeque::from([
            // Even with 4+ consecutive scans having the same unreadable count (total stays >= 2),
            // an unreadable scan never confirms loss of `usb-a`, while new readable devices report.
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![
                Ok("AppleUSBAudioEngine:other".to_string()),
                Ok("AppleUSBAudioEngine:usb-new".to_string()),
                Err(()),
            ]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
        ]);
        let mut connected = Vec::new();
        let mut woke = 0usize;

        while let Some(read) = reads.pop_front() {
            let mut next = Some(read);
            assert!(
                on_list_changed_devices(
                    &mut state,
                    || vec![mic.clone()],
                    || panic!("unreadable scan without total drop must not start removal confirmation"),
                    || next.take().unwrap().map(Vec::into_iter),
                    |uid| connected.push(uid.to_string()),
                    || woke += 1,
                )
                .is_some()
            );
            assert!(!mic.lost.load(Ordering::Acquire), "unreadable scan must never mark open mic lost");
            assert!(state.pending.is_empty(), "unreadable scan must not enter pending removal");
            assert_eq!(woke, 0);
        }
        assert_eq!(connected, vec!["usb-new".to_string()], "new readable device must still be reported once");

        // An existing pending removal is also not confirmed by an unreadable scan without a total drop.
        let mut pending_reads: VecDeque<Result<Vec<Result<String, ()>>, ()>> = VecDeque::from([
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string())]),
            Err(()),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:usb-a".to_string()), Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
        ]);
        let d0 = on_list_changed_devices(
            &mut state,
            || vec![mic.clone()],
            || {},
            || pending_reads.pop_front().unwrap().map(Vec::into_iter),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(d0, Some(CONFIRM_AFTER));
        assert!(state.pending.contains(&mic.id));

        let d1 = on_list_changed_devices(
            &mut state,
            || vec![mic.clone()],
            || {},
            || pending_reads.pop_front().unwrap().map(Vec::into_iter),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(d1, Some(CONFIRM_AFTER * 2));
        assert!(!mic.lost.load(Ordering::Acquire), "unreadable scan without total drop must not confirm pending loss");
        assert!(state.pending.contains(&mic.id));
        assert_eq!(woke, 0);

        let done = on_list_changed_devices(
            &mut state,
            || vec![mic.clone()],
            || {},
            || pending_reads.pop_front().unwrap().map(Vec::into_iter),
            |uid| connected.push(uid.to_string()),
            || woke += 1,
        );
        assert_eq!(done, None);
        assert!(!mic.lost.load(Ordering::Acquire));
        assert!(state.pending.is_empty());
        assert_eq!(woke, 0);
    }

    #[test]
    fn unreadable_scan_confirms_loss_only_when_total_devices_fall_below_last_seen() {
        use std::collections::VecDeque;

        let mic = open("usb-a");
        let mut state = WatchState::default();
        let mut reads: VecDeque<Result<Vec<Result<String, ()>>, ()>> = VecDeque::from([
            // Initial scan sees usb-a among 3 total devices (2 readable + 1 unreadable).
            Ok(vec![Ok("AppleUSBAudioEngine:usb-a".to_string()), Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            // Look 1 drops to 2 (< 3), Look 2 jumps back to 3 (usb-c arrived) -> pending, not lost.
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Ok("AppleUSBAudioEngine:usb-c".to_string()), Err(())]),
            // Next scan drops to 2 (< 3, usb-a was still last seen at 3) -> confirmed lost!
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            // Replugging usb-a while the unreadable device persists still reports usb-a connected.
            Ok(vec![Ok("AppleUSBAudioEngine:usb-a".to_string()), Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
        ]);
        let mut connected = Vec::new();
        let mut woke = 0usize;

        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![mic.clone()],
                || {},
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        let initial_connected: HashSet<String> = connected.drain(..).collect();
        assert_eq!(initial_connected, ["usb-a", "other"].map(String::from).into());
        assert!(!mic.lost.load(Ordering::Acquire));

        let mut waits = 0usize;
        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![mic.clone()],
                || waits += 1,
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            Some(CONFIRM_AFTER)
        );
        assert_eq!(waits, 1);
        assert!(!mic.lost.load(Ordering::Acquire), "Look 2 jumped back to total 3 -> cannot confirm loss");
        assert!(state.pending.contains(&mic.id));
        assert_eq!(woke, 0);
        assert_eq!(connected, vec!["usb-c".to_string()]);
        connected.clear();

        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![mic.clone()],
                || panic!("already pending; second total drop confirms immediately"),
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        assert!(mic.lost.load(Ordering::Acquire), "total fell below last seen on two observations -> lost");
        assert!(state.pending.is_empty());
        assert_eq!(woke, 1);
        assert!(connected.is_empty());

        let replugged = open("usb-a");
        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![replugged.clone()],
                || {},
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        assert!(!replugged.lost.load(Ordering::Acquire));
        assert_eq!(connected, vec!["usb-a".to_string()]);
    }

    #[test]
    fn pending_removal_belongs_to_open_instance_not_uid() {
        use std::collections::VecDeque;

        let mic_a = open("usb-a");
        let mut state = WatchState::new(["usb-a"].map(String::from).into());
        let mut looks: VecDeque<Option<HashSet<String>>> = VecDeque::from([
            // Instance A sees an omission and confirmation fails -> A goes pending.
            Some(HashSet::new()),
            None,
            // A closes and B opens with the same UID; B sees one transient omission then returns.
            Some(HashSet::new()),
            Some(["usb-a"].map(String::from).into()),
        ]);
        let mut connected = Vec::new();
        let mut woke = 0usize;

        assert_eq!(
            on_list_changed_with(
                &mut state,
                || vec![mic_a.clone()],
                || {},
                || looks.pop_front().flatten(),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            Some(CONFIRM_AFTER)
        );
        assert!(state.pending.contains(&mic_a.id));
        assert!(!mic_a.lost.load(Ordering::Acquire));
        drop(mic_a);

        let mic_b = open("usb-a");
        let mut waits = 0usize;
        assert_eq!(
            on_list_changed_with(
                &mut state,
                || vec![mic_b.clone()],
                || waits += 1,
                || looks.pop_front().flatten(),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            None
        );
        assert_eq!(waits, 1, "new instance with same uid must start clean and take a confirmation look");
        assert!(!mic_b.lost.load(Ordering::Acquire), "transient omission must not mark newly opened mic lost");
        assert_eq!(woke, 0);
        assert!(state.pending.is_empty());
    }
}
