//! Which microphones are connected, by CoreAudio's own word for it.
//!
//! A microphone opened through CoreAudio (an AUHAL unit of its own) is not tied to any other
//! capture: a camera that drops, or the device list being rebuilt when an iPhone's camera
//! reconnects, leave it running. What CoreAudio does tell us is `kAudioHardwarePropertyDevices`,
//! the list of devices, changing. This module listens to it and, when it changes, looks at only
//! what matters: an open microphone whose device is no longer in the list is marked lost (the
//! watchdog is woken and starts it again), and a device that appeared is reported as connected
//! (the watchdog is woken for the microphones waiting for it). The ones still there are left alone.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait};

/// What an open microphone shares with the watch.
#[derive(Debug)]
pub(crate) struct Open {
    pub uid: String,
    /// Its device is not in CoreAudio's list any more.
    pub lost: AtomicBool,
}

static OPEN: Mutex<Vec<Weak<Open>>> = Mutex::new(Vec::new());
static WAKE: OnceLock<Sender<()>> = OnceLock::new();

/// Registers an open microphone (and starts listening to the device list the first time).
pub(crate) fn register(uid: &str) -> Arc<Open> {
    ensure_listener();
    let open = Arc::new(Open { uid: uid.to_string(), lost: AtomicBool::new(false) });
    if let Ok(mut all) = OPEN.lock() {
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&open));
    }
    open
}

/// How many consecutive reads with the same positive number of unreadable devices are seen
/// before counting only the readable ones (so one permanently unreadable device never keeps
/// `present()` `None` forever).
const UNREADABLE_TOLERATE_AFTER: u32 = 3;

/// Result of scanning CoreAudio's input device list once.
#[derive(Debug, PartialEq, Eq)]
enum ScanIds {
    /// Enumerating the device list itself failed.
    ListError,
    /// Enumerating succeeded; `unreadable` devices lacked a readable UID.
    Ok { readable: HashSet<String>, unreadable: usize },
}

/// Tracks consecutive reads with the same number of unreadable devices across looks.
#[derive(Debug, Default)]
struct UnreadableStreak {
    count: usize,
    reads: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Look {
    /// Usable device UIDs (either every device was readable, or `UNREADABLE_TOLERATE_AFTER`
    /// consecutive reads saw the same number of unreadable devices).
    Ids(HashSet<String>),
    /// Whole-list enumeration failed (or a single-shot `Option` look returned `None`).
    ListError,
    /// At least one device UID was unreadable and the streak has not reached
    /// `UNREADABLE_TOLERATE_AFTER` yet.
    SettlingUnreadable,
}

impl Look {
    fn into_ids(self) -> Option<HashSet<String>> {
        match self {
            Self::Ids(ids) => Some(ids),
            Self::ListError | Self::SettlingUnreadable => None,
        }
    }
}

impl UnreadableStreak {
    fn step(&mut self, scan: ScanIds) -> Look {
        match scan {
            ScanIds::ListError => {
                *self = Self::default();
                Look::ListError
            }
            ScanIds::Ok { readable, unreadable: 0 } => {
                *self = Self::default();
                Look::Ids(readable)
            }
            ScanIds::Ok { readable, unreadable } => {
                if self.count == unreadable {
                    self.reads = self.reads.saturating_add(1);
                } else {
                    self.count = unreadable;
                    self.reads = 1;
                }
                if self.reads >= UNREADABLE_TOLERATE_AFTER { Look::Ids(readable) } else { Look::SettlingUnreadable }
            }
        }
    }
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

/// Reads CoreAudio's input devices now, counting only the readable UIDs once
/// `UNREADABLE_TOLERATE_AFTER` consecutive reads report the same number of unreadable devices;
/// a whole-list error always stays `ListError`.
fn present(streak: &mut UnreadableStreak) -> Look {
    streak.step(scan_ids(cpal::default_host().input_devices().map(|ds| ds.map(|d| d.id().map(|i| i.to_string())))))
}

/// The open microphones whose device is not in `present`.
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
    pending: HashSet<String>,
    retries: u32,
    unreadable: UnreadableStreak,
}

impl WatchState {
    #[cfg(test)]
    fn new(before: HashSet<String>) -> Self {
        Self { before, ..Self::default() }
    }
}

fn retry_backoff(retries: u32) -> Duration {
    CONFIRM_AFTER.saturating_mul(1u32 << retries.min(4)).min(CONFIRM_RETRY_MAX)
}

fn on_list_changed(state: &mut WatchState) -> Option<Duration> {
    let WatchState { before, pending, retries, unreadable } = state;
    on_list_changed_step(
        before,
        pending,
        retries,
        || OPEN.lock().map(|all| all.iter().filter_map(Weak::upgrade).collect()).unwrap_or_default(),
        || std::thread::sleep(CONFIRM_AFTER),
        || present(unreadable),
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
    let WatchState { before, pending, retries, unreadable } = state;
    on_list_changed_step(
        before,
        pending,
        retries,
        open_now,
        wait,
        || unreadable.step(scan_ids(devices())),
        on_connected,
        on_lost,
    )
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
    let WatchState { before, pending, retries, .. } = state;
    on_list_changed_step(
        before,
        pending,
        retries,
        open_now,
        wait,
        || match look() {
            Some(ids) => Look::Ids(ids),
            None => Look::ListError,
        },
        on_connected,
        on_lost,
    )
}

#[allow(clippy::too_many_arguments)]
fn on_list_changed_step(
    before: &mut HashSet<String>,
    pending: &mut HashSet<String>,
    retries: &mut u32,
    open_now: impl FnOnce() -> Vec<Arc<Open>>,
    wait: impl FnOnce(),
    mut look: impl FnMut() -> Look,
    mut on_connected: impl FnMut(&str),
    mut on_lost: impl FnMut(),
) -> Option<Duration> {
    let open = open_now();
    pending.retain(|uid| open.iter().any(|o| o.uid == *uid && !o.lost.load(Ordering::Acquire)));

    // A list that couldn't be had says nothing: preserve any pending removal and retry with backoff.
    // An unreadable UID streak that hasn't settled yet retries with backoff even before `pending`
    // is populated so an unplugged mic is still noticed after 3 consistent reads.
    let now = match look() {
        Look::Ids(ids) => ids,
        Look::SettlingUnreadable => {
            let delay = retry_backoff(*retries);
            *retries = retries.saturating_add(1);
            return Some(delay);
        }
        Look::ListError => {
            if pending.is_empty() {
                *retries = 0;
                return None;
            }
            let delay = retry_backoff(*retries);
            *retries = retries.saturating_add(1);
            return Some(delay);
        }
    };

    let missing: Vec<Arc<Open>> = absent(&open, &now).into_iter().filter(|o| !o.lost.load(Ordering::Acquire)).collect();
    let (confirmed_missing, fresh_missing): (Vec<Arc<Open>>, Vec<Arc<Open>>) =
        missing.into_iter().partition(|o| pending.contains(&o.uid));

    pending.clear();
    let confirmed_lost = mark_lost(&confirmed_missing, &now);
    if !confirmed_lost.is_empty() {
        tracing::warn!(devices = ?confirmed_lost, "a microphone's device left CoreAudio's list");
        on_lost();
    }

    let mut lost = Vec::new();
    let (latest, next_retry) = if !fresh_missing.is_empty() {
        // The list is rebuilt in steps (a camera coming back rebuilds it): a microphone is lost
        // only when it is still missing from a second look.
        wait();
        match look() {
            Look::Ids(again) => {
                let still: Vec<Arc<Open>> = absent(&fresh_missing, &again);
                lost = mark_lost(&still, &again);
                *retries = 0;
                (again, None)
            }
            Look::SettlingUnreadable | Look::ListError => {
                for o in &fresh_missing {
                    pending.insert(o.uid.clone());
                }
                let delay = retry_backoff(0);
                *retries = 1;
                (now, Some(delay))
            }
        }
    } else {
        *retries = 0;
        (now, None)
    };

    let added: Vec<String> = latest.difference(before).cloned().collect();
    for uid in &added {
        on_connected(uid);
    }
    if !lost.is_empty() {
        tracing::warn!(devices = ?lost, "a microphone's device left CoreAudio's list");
        on_lost();
    }
    *before = latest;
    next_retry
}

fn ensure_listener() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<()>();
        let _ = WAKE.set(tx);
        let started = std::thread::Builder::new().name("ferrocast-mic-watch".into()).spawn(move || {
            let mut state = WatchState::default();
            state.before = present(&mut state.unreadable).into_ids().unwrap_or_default();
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
        Arc::new(Open { uid: uid.into(), lost: AtomicBool::new(false) })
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
        assert!(state.pending.contains("usb-a"));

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
        assert!(state.pending.contains("usb-a"));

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
        assert!(state.pending.contains("usb-a"));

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
    fn persistent_unreadable_uid_counts_readable_devices_after_three_consistent_reads() {
        use std::collections::VecDeque;

        let mic = open("usb-a");
        let mut state = WatchState::new(["usb-a", "other"].map(String::from).into());
        let mut reads: VecDeque<Result<Vec<Result<String, ()>>, ()>> = VecDeque::from([
            // Read 1 & 2 with 1 unreadable device: stay SettlingUnreadable (None), retry with backoff.
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            // Read 3 with the same unreadable count (1): counts readable ones (usb-a is missing),
            // then Read 4 (confirmation look) still sees 1 unreadable and omits usb-a -> lost.
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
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
            Some(CONFIRM_AFTER)
        );
        assert!(!mic.lost.load(Ordering::Acquire));
        assert_eq!(woke, 0);

        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![mic.clone()],
                || {},
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |uid| connected.push(uid.to_string()),
                || woke += 1,
            ),
            Some(CONFIRM_AFTER * 2)
        );
        assert!(!mic.lost.load(Ordering::Acquire));
        assert_eq!(woke, 0);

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
        assert!(mic.lost.load(Ordering::Acquire), "unplugged mic must be noticed after 3 reads + confirmation look");
        assert_eq!(woke, 1);
        assert!(connected.is_empty());
        assert_eq!(state.before, ["other".to_string()].into());
    }

    #[test]
    fn unreadable_streak_requires_same_count_two_good_looks_and_whole_list_error_stays_none() {
        use std::collections::VecDeque;

        let mut streak = UnreadableStreak::default();
        let one_bad = || scan_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:other".to_string()), Err(())].into_iter()));
        let two_bad =
            || scan_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:other".to_string()), Err(()), Err(())].into_iter()));
        let all_good = || scan_ids::<(), ()>(Ok([Ok("AppleUSBAudioEngine:other".to_string())].into_iter()));

        // Whole-list errors stay None forever and never settle.
        for _ in 0..5 {
            assert_eq!(
                streak.step(scan_ids::<(), ()>(Err::<std::iter::Empty<Result<String, ()>>, _>(()))),
                Look::ListError
            );
        }

        // Changing unreadable count resets the 3-in-a-row requirement.
        assert_eq!(streak.step(one_bad()), Look::SettlingUnreadable);
        assert_eq!(streak.step(one_bad()), Look::SettlingUnreadable);
        assert_eq!(streak.step(two_bad()), Look::SettlingUnreadable);
        assert_eq!(streak.step(two_bad()), Look::SettlingUnreadable);
        assert_eq!(streak.step(two_bad()), Look::Ids(["other".to_string()].into()));

        // Whole-list error breaks the streak again.
        assert_eq!(streak.step(ScanIds::ListError), Look::ListError);
        assert_eq!(streak.step(one_bad()), Look::SettlingUnreadable);
        assert_eq!(streak.step(one_bad()), Look::SettlingUnreadable);
        assert_eq!(streak.step(one_bad()), Look::Ids(["other".to_string()].into()));

        // Recovering to 0 unreadable resets the streak so a later unreadable device waits 3 reads again.
        assert_eq!(streak.step(all_good()), Look::Ids(["other".to_string()].into()));
        assert_eq!(streak.step(one_bad()), Look::SettlingUnreadable);

        // A loss still needs two successful looks: if confirmation read sees a new unreadable count,
        // it goes pending rather than marking lost after one look.
        let mic = open("usb-a");
        let mut state = WatchState::new(["usb-a", "other"].map(String::from).into());
        let mut reads: VecDeque<Result<Vec<Result<String, ()>>, ()>> = VecDeque::from([
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(())]),
            // Confirmation read right after sees 2 unreadable devices (streak resets -> SettlingUnreadable).
            Ok(vec![Ok("AppleUSBAudioEngine:other".to_string()), Err(()), Err(())]),
        ]);
        let mut woke = 0usize;
        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![mic.clone()],
                || {},
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |_| {},
                || woke += 1,
            ),
            Some(CONFIRM_AFTER)
        );
        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![mic.clone()],
                || {},
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |_| {},
                || woke += 1,
            ),
            Some(CONFIRM_AFTER * 2)
        );
        // 3rd read sees missing usb-a (1st good look), 4th read resets streak (2 unreadable) -> pending, not lost!
        assert_eq!(
            on_list_changed_devices(
                &mut state,
                || vec![mic.clone()],
                || {},
                || reads.pop_front().unwrap().map(Vec::into_iter),
                |_| {},
                || woke += 1,
            ),
            Some(CONFIRM_AFTER)
        );
        assert!(!mic.lost.load(Ordering::Acquire), "one successful look must not confirm loss");
        assert!(state.pending.contains("usb-a"));
        assert_eq!(woke, 0);
    }
}
