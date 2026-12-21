//! Screen capture on Linux: a display through X11 (FFmpeg's `x11grab`), or on Wayland a screen or
//! window the desktop's portal picks (PipeWire, read by GStreamer: see `portal`), and what the
//! computer plays through PulseAudio (or PipeWire's) speaker monitor.

use super::portal;
use crate::ffsrc::{Live, LiveSound, fit};
use crate::{AvError, Picture};

/// A display that can be captured (`id`: its place in X11's list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    pub id: u32,
    pub width: u32,
    pub height: u32,
}

/// A window that can be captured (none listed on Linux yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub id: u32,
    pub title: String,
    pub app: String,
}

/// An app with a window open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub id: String,
    pub name: String,
}

/// What to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Display(u32),
    Window(u32),
}

/// The displays from `xrandr --listmonitors` (" 0: +*DP-1 2560/597x1440/336+0+0  DP-1"):
/// where each sits, (x, y, width, height).
pub fn parse_monitors(text: &str) -> Vec<(i32, i32, u32, u32)> {
    text.lines()
        .filter_map(|l| {
            let geo = l.split_whitespace().nth(2)?;
            let (w, rest) = geo.split_once('x')?;
            let w: u32 = w.split('/').next()?.parse().ok()?;
            let mut parts = rest.split('+');
            let h: u32 = parts.next()?.split('/').next()?.parse().ok()?;
            let x: i32 = parts.next()?.parse().ok()?;
            let y: i32 = parts.next()?.parse().ok()?;
            Some((x, y, w, h))
        })
        .collect()
}

fn monitors() -> Vec<(i32, i32, u32, u32)> {
    parse_monitors(&super::output_of("xrandr", &["--listmonitors"]))
}

/// Who owns window `id` now: not known on Linux (windows aren't listed yet), so a saved window
/// is always taken as it is.
pub fn window_owner(_id: u32) -> Option<Option<String>> {
    None
}

/// What can be captured now: the displays (windows aren't listed on Linux yet). On Wayland the
/// desktop's picker chooses, so there is one entry: display 0, "pick a screen or window".
pub fn shareable() -> Result<(Vec<Display>, Vec<Window>), AvError> {
    if portal::is_wayland() {
        return Ok((vec![Display { id: 0, width: 0, height: 0 }], Vec::new()));
    }
    let displays =
        monitors().iter().enumerate().map(|(i, m)| Display { id: i as u32, width: m.2, height: m.3 }).collect();
    Ok((displays, Vec::new()))
}

/// The apps with a window open (none listed on Linux yet).
pub fn apps() -> Result<Vec<App>, AvError> {
    Ok(Vec::new())
}

/// A running capture; dropping it stops.
#[derive(Debug)]
pub struct ScreenCapture {
    live: Option<Live>,
    sound: Option<LiveSound>,
    /// The Wayland share, closed when the capture is dropped.
    _share: Option<portal::Share>,
    /// Why it never started, when it ended at once (the picker was closed, GStreamer is missing).
    gone: Option<String>,
    /// What to say on the dashboard about that, once.
    notice: std::sync::Mutex<Option<crate::notices::Notice>>,
    /// What the picker offered (a screen, a window): a window that showed and stopped was closed.
    want: u32,
    /// A closed window's picture is taken away (an empty one, once), not left frozen on air;
    /// the size its pictures had.
    clear: std::sync::atomic::AtomicU8,
    size: (u32, u32),
    /// When the Wayland share started, and whether its end was said already.
    started: std::time::Instant,
    said: std::sync::atomic::AtomicBool,
}

/// Whether screens and windows are picked in the desktop's picker (a Wayland session).
pub fn is_wayland() -> bool {
    portal::is_wayland()
}

/// The display number of a Wayland Window Capture: the picker offers windows.
pub const WAYLAND_WINDOW: u32 = u32::MAX;

/// The longest a Wayland share may take to send its first picture.
const FIRST_PICTURE: std::time::Duration = std::time::Duration::from_secs(15);

/// Why a Wayland share ended, if it did: GStreamer stopped (`why`), or no picture came. A window
/// that showed and then stopped was closed: settled, so the picker isn't opened on its own.
fn share_end(why: Option<String>, want: u32, silent: bool, since: std::time::Duration) -> Option<String> {
    match why {
        Some(_) if want == portal::WINDOWS && !silent => Some(portal::WINDOW_CLOSED.into()),
        Some(w) => Some(w),
        None => no_picture(silent, since),
    }
}

/// Why a share that is `silent` (no picture yet) after `since` counts as ended, if it does.
fn no_picture(silent: bool, since: std::time::Duration) -> Option<String> {
    (silent && since > FIRST_PICTURE).then(|| "GStreamer sent no picture from the shared screen.".to_string())
}

/// FFmpeg's `x11grab` input for the X display `x` (":0"), the area (x, y, w, h) or all of it.
fn x11grab(x: &str, area: Option<(i32, i32, u32, u32)>, fps: u32, cursor: bool) -> Vec<String> {
    let mut a: Vec<String> = ["-f", "x11grab", "-framerate"].map(String::from).to_vec();
    a.push(fps.to_string());
    a.extend(["-draw_mouse".into(), if cursor { "1" } else { "0" }.into()]);
    match area {
        Some((ax, ay, w, h)) => {
            a.extend(["-video_size".into(), format!("{w}x{h}"), "-i".into(), format!("{x}+{ax},{ay}")]);
        }
        None => a.extend(["-i".into(), x.to_string()]),
    }
    a
}

impl ScreenCapture {
    pub fn start(target: Target, width: u32, height: u32, fps: u32, cursor: bool) -> Result<Self, AvError> {
        Self::start_with(target, width, height, fps, cursor, false, &[])
    }

    /// Starts capturing at up to `width`×`height`, `fps` a second; with `sound`, what the
    /// computer plays too. A 2×2 (or smaller) picture is sound only (Desktop Audio). `hide`
    /// (apps left out) isn't possible here.
    pub fn start_with(
        target: Target,
        width: u32,
        height: u32,
        fps: u32,
        cursor: bool,
        sound: bool,
        hide: &[String],
    ) -> Result<Self, AvError> {
        Self::start_for(None, target, width, height, fps, cursor, sound, hide)
    }

    /// As [`Self::start_with`], for the source `key` (its uuid): on Wayland the screen or window
    /// picked for it is kept for it alone, so each screen source keeps its own.
    #[allow(clippy::too_many_arguments)]
    pub fn start_for(
        key: Option<&str>,
        target: Target,
        width: u32,
        height: u32,
        fps: u32,
        cursor: bool,
        sound: bool,
        hide: &[String],
    ) -> Result<Self, AvError> {
        if !hide.is_empty() {
            tracing::info!("the privacy guard leaves apps out on a Mac only: on Linux the whole screen shows");
        }
        let sound = if sound {
            let input = ["-f", "pulse", "-i", "@DEFAULT_MONITOR@"].map(String::from);
            Some(LiveSound::start(&input)?)
        } else {
            None
        };
        if width <= 2 && height <= 2 {
            return Ok(ScreenCapture {
                live: None,
                sound,
                _share: None,
                gone: None,
                notice: Default::default(),
                want: portal::SCREENS,
                clear: Default::default(),
                size: (0, 0),
                started: std::time::Instant::now(),
                said: Default::default(),
            });
        }
        if portal::is_wayland() {
            // The portal's picker chooses the screen or the window: `target` says which it offers.
            let want = match target {
                Target::Display(WAYLAND_WINDOW) | Target::Window(_) => portal::WINDOWS,
                Target::Display(_) => portal::SCREENS,
            };
            return Self::start_wayland(key, want, width, height, fps, cursor, sound);
        }
        let Target::Display(i) = target else {
            return Err(AvError::Source("capturing one window works on a Mac and Windows for now".into()));
        };
        let x = std::env::var("DISPLAY").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| ":0".into());
        let m = monitors();
        // The display picked; all of the screen when X11 can't say where it is.
        let area = match m.get(i as usize) {
            Some(r) => Some(*r),
            None if m.is_empty() => None,
            None => return Err(AvError::Source(format!("display {} isn't connected", i + 1))),
        };
        let live =
            Live::start(&x11grab(&x, area, fps.clamp(1, 120), cursor), (width.max(16), height.max(16)), fps, None)?;
        Ok(ScreenCapture {
            live: Some(live),
            sound,
            _share: None,
            gone: None,
            notice: Default::default(),
            want: portal::SCREENS,
            clear: Default::default(),
            size: (0, 0),
            started: std::time::Instant::now(),
            said: Default::default(),
        })
    }

    /// A Wayland screen: the desktop's portal asks which screen or window, PipeWire's stream
    /// comes through GStreamer. Waits while the person chooses.
    fn start_wayland(
        key: Option<&str>,
        want: u32,
        width: u32,
        height: u32,
        fps: u32,
        cursor: bool,
        sound: Option<LiveSound>,
    ) -> Result<Self, AvError> {
        // What starting again won't change (the picker closed, a part missing) keeps the source
        // in the scene, says why on the dashboard once, and isn't tried again by itself.
        let opened = portal::check_gstreamer().and_then(|()| portal::open(cursor, key, want));
        let (share, fd) = match opened {
            Ok(opened) => opened,
            Err(AvError::Source(m)) if portal::is_settled(&m) => {
                tracing::info!("the Wayland screen didn't start: {m}");
                return Ok(Self::ended_at_start(m, sound));
            }
            Err(e) => return Err(e),
        };
        let max = (width.max(16), height.max(16));
        let size = fit(share.stream.size.unwrap_or(max), max);
        let cmd = portal::gst_command(fd, share.stream.node, size.0, size.1, fps.clamp(1, 120));
        let live = Live::from_command(cmd, size)?;
        Ok(ScreenCapture {
            live: Some(live),
            sound,
            _share: Some(share),
            gone: None,
            notice: Default::default(),
            want,
            clear: Default::default(),
            size,
            started: std::time::Instant::now(),
            said: Default::default(),
        })
    }

    /// A screen that didn't start for `why`, which the dashboard is told once.
    pub(crate) fn ended_at_start(why: String, sound: Option<LiveSound>) -> Self {
        let line = if why == portal::CANCELLED { "Screen sharing was cancelled" } else { "The screen can't be shared" };
        let notice = crate::notices::Notice { key: "screen-wayland", line: line.into(), detail: why.clone() };
        ScreenCapture {
            live: None,
            sound,
            _share: None,
            gone: Some(why),
            notice: std::sync::Mutex::new(Some(notice)),
            want: portal::SCREENS,
            clear: Default::default(),
            size: (0, 0),
            started: std::time::Instant::now(),
            said: Default::default(),
        }
    }

    /// What this capture wants said on the dashboard, once.
    pub fn take_notice(&self) -> Option<crate::notices::Notice> {
        self.notice.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    /// The newest frame (taken).
    pub fn take(&self) -> Option<Picture> {
        use std::sync::atomic::Ordering;
        if self.clear.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return Some(Picture::solid(self.size.0.max(1), self.size.1.max(1), [0, 0, 0, 0]));
        }
        self.live.as_ref()?.take().map(|(p, _)| p)
    }

    /// The computer's sound since the last call (when started with sound).
    pub fn take_sound(&self) -> Vec<(Vec<f32>, u64)> {
        self.sound.as_ref().map(LiveSound::take_sound).unwrap_or_default()
    }

    /// The same, for the sound pump to take from its own thread.
    pub fn sound_drain(&self) -> Option<crate::sound_pump::SoundDrain> {
        self.sound.as_ref().map(LiveSound::sound_drain)
    }

    /// Whether captured sound excludes Ferrocast's own monitor playback (`false` for Pulse `@DEFAULT_MONITOR@`).
    pub fn excludes_self_audio(&self) -> bool {
        self.sound.is_none()
    }

    /// Output device id captured by Pulse `@DEFAULT_MONITOR@`.
    pub fn loopback_device(&self) -> Option<&str> {
        self.sound.as_ref().map(|_| "default")
    }

    pub fn frames(&self) -> u64 {
        self.live.as_ref().map_or(0, Live::frames)
    }

    /// Why the capture ended, if it did.
    pub fn ended(&self) -> Option<String> {
        if self.gone.is_some() {
            return self.gone.clone();
        }
        let why = match (&self.live, &self.sound) {
            (Some(l), _) => l.ended(),
            (None, Some(s)) => s.ended(),
            (None, None) => None,
        };
        // A Wayland share whose GStreamer stopped, or never sent a picture: said on the
        // dashboard (it was only a black source), and started again by the engine.
        if self._share.is_some() {
            let silent = self.live.as_ref().is_some_and(|l| l.frames() == 0);
            let why = share_end(why, self.want, silent, self.started.elapsed());
            if let Some(w) = &why {
                self.say_once(w);
                if w == portal::WINDOW_CLOSED {
                    let _ = self.clear.compare_exchange(
                        0,
                        1,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    );
                }
            }
            return why;
        }
        why
    }

    /// Tells the dashboard once that this share stopped, and why.
    fn say_once(&self, why: &str) {
        if !self.said.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let line = if why == portal::WINDOW_CLOSED {
                "The shared window was closed"
            } else {
                "The screen can't be shared"
            };
            let n = crate::notices::Notice { key: "screen-wayland", line: line.into(), detail: why.to_string() };
            *self.notice.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_that_sends_no_picture_counts_as_ended() {
        assert_eq!(no_picture(true, std::time::Duration::from_secs(5)), None, "a moment to start");
        assert!(no_picture(true, std::time::Duration::from_secs(16)).is_some());
        assert_eq!(no_picture(false, std::time::Duration::from_secs(60)), None, "it sent pictures");
    }

    #[test]
    fn a_closed_window_stops_and_asks_for_nothing() {
        let t = std::time::Duration::from_secs(30);
        let stopped = || Some("pipewiresrc: on_state_changed".to_string());
        let closed = share_end(stopped(), portal::WINDOWS, false, t);
        assert_eq!(closed.as_deref(), Some(portal::WINDOW_CLOSED));
        assert!(portal::is_settled(portal::WINDOW_CLOSED), "not started again by itself");
        assert_eq!(share_end(stopped(), portal::SCREENS, false, t), stopped(), "a screen starts again");
        assert_eq!(
            share_end(stopped(), portal::WINDOWS, true, t),
            stopped(),
            "a window that never showed: tried again"
        );
        assert_eq!(share_end(None, portal::WINDOWS, false, t), None);
    }

    #[test]
    fn a_closed_windows_picture_is_taken_away_once() {
        let mut c = ScreenCapture::ended_at_start("x".into(), None);
        c.size = (64, 32);
        assert!(c.take().is_none(), "nothing to take away yet");
        c.clear.store(1, std::sync::atomic::Ordering::Release);
        let p = c.take().unwrap_or_else(|| panic!("an empty picture"));
        assert_eq!((p.width, p.height), (64, 32));
        assert!(p.rgba.chunks(4).all(|px| px[3] == 0), "see-through");
        assert!(c.take().is_none(), "once");
    }

    #[test]
    fn a_stopped_share_is_said_once() {
        let c = ScreenCapture::ended_at_start("x".into(), None);
        let _ = c.take_notice();
        c.said.store(false, std::sync::atomic::Ordering::Release);
        c.say_once("gst-launch-1.0 stopped");
        c.say_once("again");
        let n = c.take_notice().unwrap_or_else(|| panic!("no notice"));
        assert_eq!(n.detail, "gst-launch-1.0 stopped");
        assert_eq!(c.take_notice(), None, "said once");
    }

    #[test]
    fn a_screen_that_cant_start_says_why_once() {
        let c = ScreenCapture::ended_at_start(portal::gstreamer_missing().to_string(), None);
        let n = c.take_notice().unwrap_or_else(|| panic!("no notice"));
        assert_eq!(n.line, "The screen can't be shared");
        assert!(n.detail.contains("gstreamer1.0-pipewire"), "{}", n.detail);
        assert_eq!(c.take_notice(), None, "said once");
        assert!(c.ended().is_some_and(|w| portal::is_settled(&w)), "kept as ended, not tried again");

        let c = ScreenCapture::ended_at_start(portal::CANCELLED.into(), None);
        assert_eq!(c.take_notice().map(|n| n.line), Some("Screen sharing was cancelled".into()));
    }

    #[test]
    fn xrandr_monitors_are_read() {
        let text =
            "Monitors: 2\n 0: +*DP-1 2560/597x1440/336+0+0  DP-1\n 1: +HDMI-1 1920/527x1080/296+2560+180  HDMI-1\n";
        assert_eq!(parse_monitors(text), vec![(0, 0, 2560, 1440), (2560, 180, 1920, 1080)]);
        assert!(parse_monitors("").is_empty());
    }

    #[test]
    fn x11grab_takes_a_display_or_all() {
        let a = x11grab(":1", Some((2560, 180, 1920, 1080)), 30, false).join(" ");
        assert_eq!(a, "-f x11grab -framerate 30 -draw_mouse 0 -video_size 1920x1080 -i :1+2560,180");
        assert!(x11grab(":0", None, 60, true).join(" ").ends_with("-draw_mouse 1 -i :0"));
    }
}
