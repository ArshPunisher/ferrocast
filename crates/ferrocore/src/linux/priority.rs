//! Linux: the sound mix, the frame loop and the encoders ahead of other work, as macOS's quality of
//! service and Windows' MMCSS put them. A plain thread waited for a processor behind a busy
//! computer's builds (22 Dec): frames were missed, sound blocks came late and the recording split.
//! RealtimeKit (the system D-Bus service PipeWire and PulseAudio ask too) raises a thread for an
//! app with no rights of its own. Nothing here is ever fatal: a refused thread stays as it was.
//!
//! High priority (a nice value), never real time: the kernel kills a process whose real-time
//! thread holds a processor past RealtimeKit's limit (200 ms) without sleeping, and one slow
//! mix would take the whole app, and the recording, with it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use zbus::blocking::Proxy;
use zbus::proxy::CacheProperties;

const DEST: &str = "org.freedesktop.RealtimeKit1";
const PATH: &str = "/org/freedesktop/RealtimeKit1";

/// The nice value of the frame loop and encoders: what PipeWire's own threads ask for.
const NICE: i32 = -11;

/// The longest one call to RealtimeKit may take: a missing or stuck one never holds up a start.
const CALL_LIMIT: Duration = Duration::from_secs(1);

/// Said once: every thread after the first would fail the same way.
static SAID_NO_HIGH: AtomicBool = AtomicBool::new(false);

/// The nice value to ask for, given the lowest RealtimeKit gives (`MinNiceLevel`).
fn nice_for(min: Option<i32>) -> i32 {
    min.map_or(NICE, |m| NICE.max(m).min(0))
}

/// RealtimeKit, on the system bus (or the bus at `address`).
struct Rtkit(Proxy<'static>);

impl Rtkit {
    fn connect(address: Option<&str>) -> zbus::Result<Self> {
        let bus = match address {
            Some(a) => zbus::blocking::connection::Builder::address(a)?,
            None => zbus::blocking::connection::Builder::system()?,
        };
        let conn = bus.method_timeout(CALL_LIMIT).build()?;
        let proxy = zbus::blocking::proxy::Builder::new(&conn)
            .destination(DEST)?
            .path(PATH)?
            .interface(DEST)?
            .cache_properties(CacheProperties::No)
            .build()?;
        Ok(Rtkit(proxy))
    }

    fn high(&self, tid: u64, nice: i32) -> zbus::Result<()> {
        self.0.call_method("MakeThreadHighPriority", &(tid, nice)).map(drop)
    }
}

/// High priority for thread `tid`: through RealtimeKit, or directly where the system lets this
/// user raise a process (`RLIMIT_NICE`). Returns the nice value given.
#[allow(unsafe_code)]
fn high(rtkit: Result<&Rtkit, &str>, tid: libc::pid_t) -> Result<i32, String> {
    let min = rtkit.ok().and_then(|r| r.0.get_property::<i32>("MinNiceLevel").ok());
    let nice = nice_for(min);
    let asked = match (rtkit, u64::try_from(tid)) {
        (Ok(r), Ok(t)) => r.high(t, nice).map_err(|e| e.to_string()),
        (Err(e), _) => Err(e.to_string()),
        (_, Err(e)) => Err(e.to_string()),
    };
    let Err(why) = asked else { return Ok(nice) };
    let Ok(who) = libc::id_t::try_from(tid) else { return Err(why) };
    // SAFETY: takes no pointers; on Linux a thread's id names that thread alone.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, who, nice) } == 0 {
        return Ok(nice);
    }
    Err(format!("RealtimeKit: {why}; setpriority: {}", std::io::Error::last_os_error()))
}

fn raise(tid: libc::pid_t) {
    let rtkit = Rtkit::connect(None).map_err(|e| e.to_string());
    match high(rtkit.as_ref().map_err(String::as_str), tid) {
        Ok(nice) => tracing::info!(nice, "a sound or picture thread runs at high priority"),
        Err(e) => {
            if !SAID_NO_HIGH.swap(true, Ordering::Relaxed) {
                tracing::info!(error = %e, "sound and picture threads keep the normal priority");
            }
        }
    }
}

/// Raises the calling thread. Asked from a thread of its own: zbus's blocking calls panic inside
/// an async runtime, and a panic there must not take the caller with it.
#[allow(unsafe_code)]
fn raise_calling() {
    // SAFETY: takes nothing and can't fail.
    let tid = unsafe { libc::gettid() };
    let asked = std::thread::Builder::new()
        .name("ferrocast-rtkit".into())
        .spawn(move || raise(tid))
        .map(std::thread::JoinHandle::join);
    if !matches!(asked, Ok(Ok(()))) {
        tracing::debug!("a thread's priority couldn't be asked for");
    }
}

/// The calling thread (the sound mix, the frame loop, an encoder, a sound helper) at high
/// priority.
pub fn raise_high() {
    raise_calling();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nice_value_stays_within_what_realtimekit_gives() {
        assert_eq!(nice_for(Some(-15)), -11);
        assert_eq!(nice_for(Some(-5)), -5);
        assert_eq!(nice_for(Some(3)), 0, "never lower than normal");
        assert_eq!(nice_for(None), -11);
    }

    #[test]
    fn a_bus_that_isnt_there_is_an_error_at_once() {
        let t = std::time::Instant::now();
        assert!(Rtkit::connect(Some("unix:path=/nonexistent/ferrocast-test-bus")).is_err());
        assert!(t.elapsed() < Duration::from_secs(2));
    }
}
