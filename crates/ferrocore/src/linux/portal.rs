//! Screen capture on a Wayland desktop: the desktop portal's ScreenCast (the system asks which
//! screen or window to share) and PipeWire's stream, read by GStreamer's `pipewiresrc`.
//! X11's `x11grab` only shows black on Wayland, so a Wayland session comes here instead.

use crate::AvError;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

/// What the picture says when the person closes the system's picker. The engine stops asking
/// again by itself on this (`engine.rs` `is_permission_end`).
pub const CANCELLED: &str = "Screen sharing was cancelled. Add the screen again to share it.";

const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";

/// Whether this is a Wayland session, from the two variables that say so.
pub fn is_wayland_env(wayland_display: Option<&str>, session_type: Option<&str>) -> bool {
    wayland_display.is_some_and(|d| !d.is_empty()) || session_type.is_some_and(|t| t.eq_ignore_ascii_case("wayland"))
}

/// Whether this process runs in a Wayland session.
pub fn is_wayland() -> bool {
    is_wayland_env(std::env::var("WAYLAND_DISPLAY").ok().as_deref(), std::env::var("XDG_SESSION_TYPE").ok().as_deref())
}

/// The message for a missing GStreamer or PipeWire plugin.
pub fn gstreamer_missing() -> AvError {
    AvError::Source(
        "On Wayland, screen capture needs GStreamer's PipeWire plugin: install gstreamer1.0-pipewire and \
         gstreamer1.0-tools (Fedora: gstreamer1 and pipewire-gstreamer), then add the screen again."
            .into(),
    )
}

/// Whether a screen that didn't start for `why` would fail the same way if tried again at once:
/// the picker was closed, or GStreamer or the portal is missing. Trying again would pop the picker
/// up again and again, or fail again; the person adds the screen again instead.
pub fn is_settled(why: &str) -> bool {
    let text = |e: AvError| e.to_string();
    why == CANCELLED || why == WINDOW_CLOSED || why == text(gstreamer_missing()) || why == text(portal_missing())
}

/// A shared window that was closed: it can't come back by itself, and starting again would
/// open the picker on its own each time ("Pick again" picks another).
pub const WINDOW_CLOSED: &str = "The shared window was closed. Use Pick again to share another.";

/// The message when the portal isn't running.
pub fn portal_missing() -> AvError {
    AvError::Source(
        "On Wayland, screen capture needs xdg-desktop-portal with your desktop's portal (xdg-desktop-portal-kde, \
         -gnome or -wlr) running."
            .into(),
    )
}

/// The error for a portal answer other than "done" (0); 1 is the person closing the picker.
pub fn response_error(code: u32) -> AvError {
    match code {
        1 => AvError::Source(CANCELLED.into()),
        n => AvError::Source(format!("The desktop couldn't share the screen (portal answer {n}).")),
    }
}

/// A command for one of the system's GStreamer tools. An AppImage points the app's library path,
/// GStreamer's plugin path and more at its own folders, which don't fit the system's tools: then
/// the system's `pipewiresrc` looked missing and the screen stayed empty (21 Dec, KDE Wayland).
fn host_tool(program: &str) -> Command {
    let mut cmd = Command::new(program);
    if let Some(appdir) = std::env::var_os("APPDIR").filter(|d| !d.is_empty()) {
        for (name, value) in host_env(std::env::vars_os(), std::path::Path::new(&appdir)) {
            match value {
                Some(v) => cmd.env(name, v),
                None => cmd.env_remove(name),
            };
        }
    }
    cmd
}

/// The changes that take an AppImage at `appdir` out of `vars`: each variable that leads into it
/// keeps only its other folders (the person's own), or goes when none are left.
fn host_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    appdir: &std::path::Path,
) -> Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> {
    let inside = appdir.as_os_str().as_encoded_bytes();
    vars.into_iter()
        .filter(|(name, value)| {
            !matches!(name.to_str(), Some("APPDIR" | "APPIMAGE" | "ARGV0" | "OWD"))
                && value.as_encoded_bytes().windows(inside.len().max(1)).any(|w| w == inside)
        })
        .map(|(name, value)| {
            let kept: Vec<_> =
                std::env::split_paths(&value).filter(|p| !p.as_os_str().is_empty() && !p.starts_with(appdir)).collect();
            let joined = std::env::join_paths(kept).ok().filter(|j| !j.is_empty());
            (name, joined)
        })
        .collect()
}

/// Checks that GStreamer and its PipeWire source are there.
pub fn check_gstreamer() -> Result<(), AvError> {
    let found = host_tool("gst-inspect-1.0")
        .args(["--exists", "pipewiresrc"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let launch = host_tool("gst-launch-1.0")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match (found, launch) {
        (Ok(a), Ok(b)) if a.success() && b.success() => Ok(()),
        _ => {
            tracing::warn!("gst-launch-1.0 or GStreamer's pipewiresrc is missing");
            Err(gstreamer_missing())
        }
    }
}

/// `gst-launch-1.0`'s arguments: the portal's PipeWire connection arrives as stdin (fd 0), the
/// stream is `node`, and raw RGBA pictures `w`x`h` at `fps` go to stdout.
pub fn gst_args(node: u32, w: u32, h: u32, fps: u32) -> Vec<String> {
    let caps = format!("video/x-raw,format=RGBA,width={w},height={h},framerate={}/1", fps.max(1));
    let mut a: Vec<String> = ["-q", "pipewiresrc", "fd=0"].map(String::from).to_vec();
    a.push(format!("path={node}"));
    a.push("do-timestamp=true".into());
    // `drop-only`: a still screen sends one picture and nothing more until something changes, and
    // plain `videorate` held that picture back until a second came (a black source; Codex's
    // review). Only dropping, the first picture goes out at once.
    for part in ["!", "videoconvert", "!", "videoscale", "!", "videorate", "drop-only=true", "!"] {
        a.push(part.into());
    }
    a.push(caps);
    a.extend(["!", "fdsink", "fd=1"].map(String::from));
    a
}

/// Starts `gst-launch-1.0` reading the PipeWire stream through `fd`.
pub fn gst_command(fd: OwnedFd, node: u32, w: u32, h: u32, fps: u32) -> Command {
    let mut cmd = host_tool("gst-launch-1.0");
    cmd.args(gst_args(node, w, h, fps)).stdin(Stdio::from(fd));
    cmd
}

/// A saved restore token as it should be kept: trimmed, short, no control characters.
pub fn clean_token(raw: &str) -> Option<String> {
    let t = raw.trim();
    (!t.is_empty() && t.len() <= 256 && !t.chars().any(char::is_control)).then(|| t.to_string())
}

/// Where the restore tokens live (the app's data folder, `FERROCAST_HOME` when set).
fn token_path() -> Option<PathBuf> {
    let dir = match std::env::var_os("FERROCAST_HOME").filter(|h| !h.is_empty()) {
        Some(h) => PathBuf::from(h),
        None => {
            let base = std::env::var_os("XDG_DATA_HOME")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
            base.join(if cfg!(debug_assertions) { "Ferrocast-dev" } else { "Ferrocast" })
        }
    };
    Some(dir.join("screencast-tokens.json"))
}

/// The most shares kept: one for each screen source, the newest kept.
const MAX_TOKENS: usize = 64;

/// The kept shares, oldest first: (the source's key, its restore token). A token is the portal's
/// for one share only: each screen source keeps its own, or a second source got the first one's
/// screen without asking, and the two took each other's turn (Codex's review).
fn parse_tokens(text: &str) -> Vec<(String, String)> {
    let list: Vec<(String, String)> = serde_json::from_str(text).unwrap_or_default();
    list.into_iter().filter_map(|(k, t)| Some((k, clean_token(&t)?))).collect()
}

/// `list` with `key`'s token now `token` (the newest), at most [`MAX_TOKENS`] long.
fn with_token(mut list: Vec<(String, String)>, key: &str, token: &str) -> Vec<(String, String)> {
    list.retain(|(k, _)| k != key);
    list.push((key.to_string(), token.to_string()));
    let extra = list.len().saturating_sub(MAX_TOKENS);
    list.drain(..extra);
    list
}

/// One change to the kept tokens at a time (two screen sources can open at once).
static TOKENS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn read_token(key: &str) -> Option<String> {
    let _one = TOKENS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let text = std::fs::read_to_string(token_path()?).ok()?;
    parse_tokens(&text).into_iter().find(|(k, _)| k == key).map(|(_, t)| t)
}

fn write_token(key: &str, token: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let _one = TOKENS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(path) = token_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let list = with_token(parse_tokens(&std::fs::read_to_string(&path).unwrap_or_default()), key, token);
    let text = serde_json::to_string(&list).unwrap_or_default();
    // Written whole beside it, then put in its place: a crash mid-write never loses the others.
    // A name of this process's own: another one (the example tool) never writes the same file.
    let new = path.with_extension(format!("json.{}.new", std::process::id()));
    let saved = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&new)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&new, &path));
    if let Err(e) = saved {
        tracing::warn!(error = %e, "couldn't keep the screen share's restore token");
    }
}

/// The request's object path for `token` on a connection named `unique` (":1.42").
pub fn request_path(unique: &str, token: &str) -> String {
    format!("{PATH}/request/{}/{token}", unique.trim_start_matches(':').replace('.', "_"))
}

/// The stream the portal opened: its PipeWire node and (when it says) its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub node: u32,
    pub size: Option<(u32, u32)>,
}

type Results = HashMap<String, OwnedValue>;

/// The first stream, the new restore token and how long the share is kept (`persist_mode`: 0 not,
/// 1 while the app runs, 2 until revoked) from `Start`'s answer.
pub fn parse_start(results: &Results) -> Result<(StreamInfo, Option<String>, Option<u32>), AvError> {
    let streams = results
        .get("streams")
        .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v.try_clone().ok()?).ok())
        .unwrap_or_default();
    let (node, props) =
        streams.into_iter().next().ok_or_else(|| AvError::Source("The desktop shared no screen.".into()))?;
    let size = props
        .get("size")
        .and_then(|v| <(i32, i32)>::try_from(v.try_clone().ok()?).ok())
        .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)))
        .filter(|(w, h)| *w > 0 && *h > 0);
    let token = results.get("restore_token").and_then(|v| String::try_from(v.try_clone().ok()?).ok());
    let persist = results.get("persist_mode").and_then(|v| u32::try_from(v.try_clone().ok()?).ok());
    Ok((StreamInfo { node, size }, token.and_then(|t| clean_token(&t)), persist))
}

fn session_path(results: &Results) -> Option<String> {
    let v = results.get("session_handle")?.try_clone().ok()?;
    String::try_from(v.try_clone().ok()?).ok().or_else(|| ObjectPath::try_from(v).ok().map(|p| p.to_string()))
}

fn portal_err(e: zbus::Error) -> AvError {
    let text = e.to_string();
    if text.contains("ServiceUnknown") || text.contains("NameHasNoOwner") || text.contains("org.freedesktop.DBus.Error")
    {
        tracing::warn!(error = %text, "the desktop portal isn't answering");
        return portal_missing();
    }
    tracing::warn!(error = %text, "the screen portal failed");
    AvError::Source("The desktop's screen sharing failed. Is xdg-desktop-portal running?".into())
}

/// An open share: dropping it closes the portal's session (the picture stops).
#[derive(Debug)]
pub struct Share {
    conn: Connection,
    session: String,
    pub stream: StreamInfo,
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Ok(p) = Proxy::new(&self.conn, DEST, self.session.as_str(), "org.freedesktop.portal.Session") {
            let _ = p.call_method("Close", &());
        }
    }
}

struct Portal {
    conn: Connection,
    cast: Proxy<'static>,
    n: u32,
}

impl Portal {
    /// Calls a method that answers through a Request (the answer comes as a `Response` signal):
    /// listens first, so the answer can't be missed, then waits for it.
    fn request(
        &mut self,
        call: impl FnOnce(&Proxy<'static>) -> zbus::Result<zbus::Message>,
        token: &str,
    ) -> Result<Results, AvError> {
        let unique = self.conn.unique_name().map(|n| n.to_string()).unwrap_or_default();
        let path = request_path(&unique, token);
        let req = Proxy::new(&self.conn, DEST, path, "org.freedesktop.portal.Request").map_err(portal_err)?;
        // The answer is waited for with a limit: a picker nobody answers is closed, not waited
        // on for ever (it held an opening thread and its session; Codex's review).
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|e| AvError::Source(format!("the screen picker couldn't be waited for ({e})")))?;
        let mut answers = rt.block_on(req.inner().receive_signal("Response")).map_err(portal_err)?;
        call(&self.cast).map_err(portal_err)?;
        let msg = match next_within(&rt, &mut answers, PICK_LIMIT) {
            Some(Some(msg)) => msg,
            Some(None) => return Err(portal_missing()),
            None => {
                tracing::info!("the screen picker wasn't answered in time: closed");
                let _ = req.call_method("Close", &());
                return Err(AvError::Source(CANCELLED.into()));
            }
        };
        let (code, results): (u32, Results) = msg
            .body()
            .deserialize()
            .map_err(|e| AvError::Source(format!("The desktop's answer wasn't understood ({e}).")))?;
        if code != 0 {
            return Err(response_error(code));
        }
        Ok(results)
    }

    fn token(&mut self, what: &str) -> String {
        self.n += 1;
        format!("ferrocast_{what}_{}_{}", std::process::id(), self.n)
    }
}

/// Asks the desktop for a screen or window (the picker shows unless the saved token still
/// holds), and opens its PipeWire connection. Blocks while the person chooses.
/// The next item of `stream`, or `None` when `limit` passed first. The timer is made inside the
/// runtime (made outside it, Tokio panics: every share failed; Codex's review).
fn next_within<S: futures_core::Stream + Unpin>(
    rt: &tokio::runtime::Runtime,
    stream: &mut S,
    limit: std::time::Duration,
) -> Option<Option<S::Item>> {
    rt.block_on(async {
        let next = std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx));
        tokio::time::timeout(limit, next).await.ok()
    })
}

/// The longest the picker waits for an answer; then it's closed, as if cancelled. Under the
/// engine's 60 s limit for an opening source, so its answer (cancelled: no second picker on its
/// own; "Pick again" asks again) still counts, and no second open waits behind it.
const PICK_LIMIT: std::time::Duration = std::time::Duration::from_secs(50);

/// The longest a call to the portal may take.
const CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The longest a share waits for the one before it while nothing is answered: that one's whole
/// picker and its other calls.
const TURN_LIMIT: std::time::Duration = PICK_LIMIT.saturating_add(CALL_LIMIT.saturating_mul(4));

/// Who is asking the desktop for a share, and who waits.
#[derive(Debug)]
struct Turns {
    busy: bool,
    waiting: usize,
    done: u64,
}

/// The shares being asked for: one at a time, for all sources.
#[derive(Debug)]
struct Queue {
    turns: std::sync::Mutex<Turns>,
    answered: std::sync::Condvar,
}

static PICKING: Queue = Queue::new();

impl Queue {
    const fn new() -> Self {
        Queue {
            turns: std::sync::Mutex::new(Turns { busy: false, waiting: 0, done: 0 }),
            answered: std::sync::Condvar::new(),
        }
    }

    fn turns(&self) -> std::sync::MutexGuard<'_, Turns> {
        self.turns.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// One picker at a time: every screen source opening at once stacked the same picker over
    /// itself, with nothing to say which was for which (22 Dec). The next waits (on the engine's
    /// opening thread) until the one before is answered. That also keeps one picker per source:
    /// the engine's second open for it waits, then mostly needs none, the share being kept.
    fn wait(&self, limit: std::time::Duration) -> Result<Picking<'_>, AvError> {
        let mut turns = self.turns();
        turns.waiting += 1;
        let (mut done, mut until) = (turns.done, std::time::Instant::now() + limit);
        while turns.busy {
            // Each answer moves the queue on: the wait is for the one in front, not all of them.
            if turns.done != done {
                (done, until) = (turns.done, std::time::Instant::now() + limit);
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                // Never waited on for ever: it's as if cancelled (the engine doesn't ask again
                // on its own; "Pick again" does).
                turns.waiting -= 1;
                return Err(AvError::Source(CANCELLED.into()));
            }
            turns = self.answered.wait_timeout(turns, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
        turns.waiting -= 1;
        turns.busy = true;
        Ok(Picking(self))
    }

    fn in_use(&self) -> bool {
        let turns = self.turns();
        turns.busy || turns.waiting > 0
    }
}

/// This share's turn, until dropped.
#[derive(Debug)]
pub(crate) struct Picking<'a>(&'a Queue);

impl Drop for Picking<'_> {
    fn drop(&mut self) {
        let mut turns = self.0.turns();
        turns.busy = false;
        turns.done = turns.done.wrapping_add(1);
        drop(turns);
        self.0.answered.notify_all();
    }
}

/// Waits for the turn to ask the desktop for a share.
pub(crate) fn take_turn() -> Result<Picking<'static>, AvError> {
    PICKING.wait(TURN_LIMIT)
}

/// Whether a share is being asked for or waiting its turn: the engine doesn't count that time
/// against a screen's opening (`engine.rs` `watchdog_step`).
pub(crate) fn picking() -> bool {
    PICKING.in_use()
}

/// Asks the desktop to share a screen or window for the source `key` (its uuid; None: one share
/// for all, as the example tool does).
/// What the picker offers: screens (1), windows (2).
pub const SCREENS: u32 = 1;
/// See [`SCREENS`].
pub const WINDOWS: u32 = 2;

/// The kinds of share to ask for: `want`, or all the desktop has when it has none of them
/// (a desktop without window sharing still shares a screen).
pub fn share_types(want: u32, available: u32) -> u32 {
    match available {
        0 => want,
        a if want & a != 0 => want & a,
        a => a,
    }
}

pub fn open(cursor: bool, key: Option<&str>, want: u32) -> Result<(Share, OwnedFd), AvError> {
    let key = key.unwrap_or("");
    let _turn = take_turn()?;
    // A portal that stops answering can't hold a call for ever: closing a share runs where the
    // source goes away, which can be the window's thread (Codex's review). The picker's answer
    // is a signal, not a call's reply, so a person can take their time with it.
    let conn = zbus::blocking::connection::Builder::session()
        .map(|b| b.method_timeout(CALL_LIMIT))
        .and_then(zbus::blocking::connection::Builder::build)
        .map_err(portal_err)?;
    let cast = Proxy::new(&conn, DEST, PATH, CAST).map_err(portal_err)?;
    let version = cast.get_property::<u32>("version").map_err(portal_err)?;
    let modes = cast.get_property::<u32>("AvailableCursorModes").unwrap_or(0);
    let types = share_types(want, cast.get_property::<u32>("AvailableSourceTypes").unwrap_or(0));
    let mut p = Portal { conn: conn.clone(), cast, n: 0 };

    let (t1, t2) = (p.token("req"), p.token("session"));
    let mut o: HashMap<&str, Value<'_>> = HashMap::new();
    o.insert("handle_token", Value::from(t1.as_str()));
    o.insert("session_handle_token", Value::from(t2.as_str()));
    let created = p.request(|c| c.call_method("CreateSession", &(o,)), &t1)?;
    let session = session_path(&created).ok_or_else(|| AvError::Source("The desktop opened no session.".into()))?;
    // From here on the session closes with `share` (or when an error leaves).
    let mut share = Share { conn: conn.clone(), session: session.clone(), stream: StreamInfo { node: 0, size: None } };

    let t = p.token("select");
    let session_obj = ObjectPath::try_from(session.as_str()).map_err(|e| AvError::Source(e.to_string()))?;
    let mut o: HashMap<&str, Value<'_>> = HashMap::new();
    o.insert("handle_token", Value::from(t.as_str()));
    // A screen, or a window (Window Capture), one of them.
    o.insert("types", Value::from(types));
    o.insert("multiple", Value::from(false));
    if modes != 0 {
        // 2: the cursor drawn into the picture; 1: left out.
        o.insert("cursor_mode", Value::from(if cursor && modes & 2 != 0 { 2u32 } else { 1u32 }));
    }
    let saved = read_token(key);
    if version >= 4 {
        // 2: keep it until the person revokes it, so the picker isn't asked every start.
        o.insert("persist_mode", Value::from(2u32));
        if let Some(tok) = &saved {
            o.insert("restore_token", Value::from(tok.as_str()));
        }
    }
    // Never the token itself: it opens the screen without asking.
    tracing::info!(
        source = key,
        portal_version = version,
        token_sent = version >= 4 && saved.is_some(),
        "asking to share"
    );
    p.request(|c| c.call_method("SelectSources", &(&session_obj, o)), &t)?;

    let t = p.token("start");
    let mut o: HashMap<&str, Value<'_>> = HashMap::new();
    o.insert("handle_token", Value::from(t.as_str()));
    let started = p.request(|c| c.call_method("Start", &(&session_obj, "", o)), &t)?;
    let (stream, token, persist_mode) = parse_start(&started)?;
    tracing::info!(
        source = key,
        token_returned = started.contains_key("restore_token"),
        token_usable = token.is_some(),
        persist_mode = ?persist_mode,
        "the desktop's answer to the share"
    );
    if let Some(tok) = token
        && saved.as_deref() != Some(tok.as_str())
    {
        write_token(key, &tok);
    }
    share.stream = stream;

    let none: HashMap<&str, Value<'_>> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = p.cast.call("OpenPipeWireRemote", &(&session_obj, none)).map_err(portal_err)?;
    tracing::info!(node = share.stream.node, "the desktop shared a screen");
    Ok((share, fd.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gstreamer_runs_with_the_systems_folders_not_the_appimages() {
        let os = |s: &str| std::ffi::OsString::from(s);
        let vars = [
            ("LD_LIBRARY_PATH", "/tmp/.mount_Fx/usr/lib/:/tmp/.mount_Fx/lib64/:/opt/mine/lib"),
            ("GST_PLUGIN_SYSTEM_PATH_1_0", "/tmp/.mount_Fx/usr/lib/gstreamer-1.0:"),
            ("GIO_MODULE_DIR", "/tmp/.mount_Fx//usr/lib/gio/modules"),
            ("PATH", "/tmp/.mount_Fx/usr/bin/:/usr/bin"),
            ("APPDIR", "/tmp/.mount_Fx"),
            ("HOME", "/home/me"),
        ]
        .map(|(k, v)| (os(k), os(v)));
        let mut got = host_env(vars, std::path::Path::new("/tmp/.mount_Fx"));
        got.sort();
        assert_eq!(
            got,
            vec![
                (os("GIO_MODULE_DIR"), None),
                (os("GST_PLUGIN_SYSTEM_PATH_1_0"), None),
                (os("LD_LIBRARY_PATH"), Some(os("/opt/mine/lib"))),
                (os("PATH"), Some(os("/usr/bin"))),
            ]
        );
        // A folder that only starts with the same letters is the person's own.
        let vars = [(os("LD_LIBRARY_PATH"), os("/tmp/.mount_Fxy/lib"))];
        assert_eq!(
            host_env(vars, std::path::Path::new("/tmp/.mount_Fx")),
            vec![(os("LD_LIBRARY_PATH"), Some(os("/tmp/.mount_Fxy/lib")))]
        );
    }

    #[test]
    fn wayland_is_found_from_either_variable() {
        assert!(is_wayland_env(Some("wayland-0"), None));
        assert!(is_wayland_env(None, Some("wayland")));
        assert!(is_wayland_env(Some(""), Some("Wayland")));
        assert!(!is_wayland_env(None, Some("x11")));
        assert!(!is_wayland_env(Some(""), None));
        assert!(!is_wayland_env(None, None));
    }

    #[test]
    fn gstreamer_gets_the_stream_and_the_size() {
        let a = gst_args(57, 1280, 720, 30).join(" ");
        assert_eq!(
            a,
            "-q pipewiresrc fd=0 path=57 do-timestamp=true ! videoconvert ! videoscale ! videorate drop-only=true ! \
             video/x-raw,format=RGBA,width=1280,height=720,framerate=30/1 ! fdsink fd=1"
        );
        assert!(gst_args(1, 2, 2, 0).join(" ").contains("framerate=1/1"));
    }

    /// A stream that never answers, and one that answers at once.
    struct Silent;
    impl futures_core::Stream for Silent {
        type Item = u8;
        fn poll_next(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<Option<u8>> {
            std::task::Poll::Pending
        }
    }
    struct Answers(Option<u8>);
    impl futures_core::Stream for Answers {
        type Item = u8;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<u8>> {
            std::task::Poll::Ready(self.0.take())
        }
    }

    #[test]
    fn a_window_source_asks_for_windows() {
        assert_eq!(share_types(WINDOWS, SCREENS | WINDOWS), WINDOWS);
        assert_eq!(share_types(SCREENS, SCREENS | WINDOWS), SCREENS);
        assert_eq!(share_types(WINDOWS, SCREENS), SCREENS, "no window sharing: a screen");
        assert_eq!(share_types(WINDOWS, 0), WINDOWS, "a desktop that doesn't say");
    }

    #[test]
    fn the_pickers_answer_is_waited_for_with_a_limit() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap_or_else(|e| panic!("{e}"));
        let short = std::time::Duration::from_millis(50);
        assert_eq!(next_within(&rt, &mut Answers(Some(7)), short), Some(Some(7)), "an answer is taken");
        assert_eq!(next_within(&rt, &mut Answers(None), short), Some(None), "a closed stream says so");
        let t = std::time::Instant::now();
        assert_eq!(next_within(&rt, &mut Silent, short), None, "no answer: the limit");
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn a_still_screens_first_picture_is_not_held_back() {
        let a = gst_args(7, 64, 32, 30);
        let at = a.iter().position(|x| x == "videorate").unwrap_or_else(|| panic!("{a:?}"));
        assert_eq!(a[at + 1], "drop-only=true");
    }

    #[test]
    fn one_picker_at_a_time_for_all_sources() {
        static QUEUE: Queue = Queue::new();
        let limit = std::time::Duration::from_secs(5);
        let first = QUEUE.wait(limit).unwrap_or_else(|e| panic!("{e}"));
        let (tx, rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            let turn = QUEUE.wait(limit).map(drop);
            let _ = tx.send(turn.is_ok());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "the second waits for the first");
        assert!(QUEUE.in_use());
        drop(first);
        assert_eq!(rx.recv_timeout(limit), Ok(true), "it goes on once the first is answered");
        assert!(second.join().is_ok());
        assert!(!QUEUE.in_use());
    }

    #[test]
    fn a_picker_is_not_waited_for_for_ever() {
        static QUEUE: Queue = Queue::new();
        let short = std::time::Duration::from_millis(50);
        let first = QUEUE.wait(short).unwrap_or_else(|e| panic!("{e}"));
        let e = QUEUE.wait(short).map(drop).err().map(|e| e.to_string());
        assert_eq!(e, Some(AvError::Source(CANCELLED.into()).to_string()));
        assert!(QUEUE.in_use(), "the first still has its turn");
        drop(first);
        assert!(!QUEUE.in_use(), "one that gave up isn't counted as waiting");
    }

    #[test]
    fn each_screen_source_keeps_its_own_share() {
        let list = with_token(Vec::new(), "screen-a", "tok-a");
        let list = with_token(list, "window-b", "tok-b");
        let text = serde_json::to_string(&list).unwrap_or_default();
        let back = parse_tokens(&text);
        let of = |k: &str| back.iter().find(|(key, _)| key == k).map(|(_, t)| t.clone());
        assert_eq!(of("screen-a").as_deref(), Some("tok-a"));
        assert_eq!(of("window-b").as_deref(), Some("tok-b"), "the second source has its own");

        // A new token for one source replaces only its own.
        let back = with_token(back, "screen-a", "tok-a2");
        assert_eq!(back, vec![("window-b".into(), "tok-b".into()), ("screen-a".into(), "tok-a2".into())]);

        // At most MAX_TOKENS, the oldest go first; a broken file is no tokens.
        let mut many = Vec::new();
        for i in 0..MAX_TOKENS + 3 {
            many = with_token(many, &format!("s{i}"), "t");
        }
        assert_eq!(many.len(), MAX_TOKENS);
        assert_eq!(many[0].0, "s3");
        assert!(parse_tokens("not json").is_empty());
    }

    #[test]
    fn tokens_are_cleaned() {
        assert_eq!(clean_token("  abc-123\n").as_deref(), Some("abc-123"));
        assert_eq!(clean_token("   "), None);
        assert_eq!(clean_token("a\u{0}b"), None);
        assert_eq!(clean_token(&"x".repeat(300)), None);
    }

    #[test]
    fn request_paths_follow_the_portal_rule() {
        assert_eq!(request_path(":1.42", "tok"), "/org/freedesktop/portal/desktop/request/1_42/tok");
    }

    #[test]
    fn answers_become_clear_messages() {
        assert_eq!(response_error(1).to_string(), AvError::Source(CANCELLED.into()).to_string());
        assert!(response_error(2).to_string().contains("portal answer 2"));
        assert!(gstreamer_missing().to_string().contains("gstreamer1.0-pipewire"));
        assert!(portal_missing().to_string().contains("xdg-desktop-portal"));
    }

    #[test]
    fn start_answer_is_read() {
        let mut props: HashMap<String, Value<'_>> = HashMap::new();
        props.insert("size".into(), Value::from((1920i32, 1080i32)));
        let streams = Value::new(vec![(57u32, props)]);
        let mut r: Results = HashMap::new();
        r.insert("streams".into(), OwnedValue::try_from(streams).unwrap_or_else(|e| panic!("{e}")));
        r.insert("restore_token".into(), OwnedValue::try_from(Value::from(" tok ")).unwrap_or_else(|e| panic!("{e}")));
        let (s, t, persist) = parse_start(&r).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(s, StreamInfo { node: 57, size: Some((1920, 1080)) });
        assert_eq!(t.as_deref(), Some("tok"));
        assert_eq!(persist, None, "an older portal doesn't say");
        r.insert("persist_mode".into(), OwnedValue::from(2u32));
        assert_eq!(parse_start(&r).unwrap_or_else(|e| panic!("{e}")).2, Some(2));
        assert!(parse_start(&HashMap::new()).is_err());
    }
}
