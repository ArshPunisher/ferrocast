//! Cameras (Video4Linux) and microphones (PulseAudio or PipeWire) on Linux, read by FFmpeg.

use std::path::Path;

use crate::ffsrc::{Live, LiveSound};
use crate::{AvError, Picture};

/// A camera or microphone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Stable between runs (what a scene saves): a camera's `/dev/videoN`, a microphone's
    /// PulseAudio source name.
    pub id: String,
    pub name: String,
}

/// The cameras under `sys` (`/sys/class/video4linux`): each device's main node (index 0; the
/// others are its metadata), by name.
pub fn cameras_in(sys: &Path) -> Vec<Device> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).map(|s| s.trim().to_string()).ok();
    let mut out: Vec<Device> = std::fs::read_dir(sys)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let node = e.file_name().to_string_lossy().into_owned();
            if !node.starts_with("video") || read(e.path().join("index")).is_some_and(|i| i != "0") {
                return None;
            }
            let name = read(e.path().join("name")).unwrap_or_else(|| node.clone());
            Some(Device { id: format!("/dev/{node}"), name })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Cameras connected now.
pub fn cameras() -> Vec<Device> {
    cameras_in(Path::new("/sys/class/video4linux"))
}

/// Returns `true` when V4L2 device `id` is currently connected.
pub fn is_connected(id: &str) -> bool {
    cameras().into_iter().any(|d| d.id == id)
}

/// PulseAudio's sources from `pactl list short sources` (index, name, driver…), without the
/// speakers' monitors (that's what the computer plays, not a microphone).
pub fn parse_sources(text: &str) -> Vec<Device> {
    text.lines()
        .filter_map(|l| l.split('\t').nth(1))
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.ends_with(".monitor"))
        .map(|n| Device { id: n.to_string(), name: n.to_string() })
        .collect()
}

/// PulseAudio's sources from `pactl list sources` (in the C locale): each source's name and
/// the name people know it by ("KREO KAST Analog Stereo", not `alsa_input.usb-…`), without the
/// speakers' monitors. A source with no description keeps its name.
pub fn parse_long_sources(text: &str) -> Vec<Device> {
    let mut out: Vec<Device> = Vec::new();
    let mut add = |id: Option<String>, name: Option<String>| {
        if let Some(id) = id.filter(|i| !i.is_empty() && !i.ends_with(".monitor")) {
            let name = name.filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone());
            out.push(Device { id, name });
        }
    };
    let (mut id, mut name) = (None, None);
    for line in text.lines() {
        if line.starts_with("Source #") {
            add(id.take(), name.take());
        } else if let Some(v) = line.trim_start().strip_prefix("Name: ") {
            id.get_or_insert_with(|| v.trim().to_string());
        } else if let Some(v) = line.trim_start().strip_prefix("Description: ") {
            name.get_or_insert_with(|| v.trim().to_string());
        }
    }
    add(id, name);
    out
}

/// Microphones and other inputs connected now, by the names people know them by.
pub fn microphones() -> Vec<Device> {
    let long = std::process::Command::new("pactl")
        .args(["list", "sources"])
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let named = parse_long_sources(&long);
    if named.is_empty() { parse_sources(&super::output_of("pactl", &["list", "short", "sources"])) } else { named }
}

/// Monotonic counter bumped when connected devices change (no background monitor on Linux).
pub fn hotplug_epoch() -> u64 {
    0
}

/// A running camera or microphone; dropping it stops.
#[derive(Debug)]
pub struct Capture {
    live: Option<Live>,
    sound: Option<LiveSound>,
}

impl Capture {
    /// What this capture wants said on the dashboard (nothing here).
    pub fn take_notice(&self) -> Option<crate::notices::Notice> {
        None
    }

    /// A camera by its device (`/dev/videoN`).
    pub fn camera(spec: &crate::engine::CameraSpec) -> Result<Self, AvError> {
        let id = spec.id.as_str();
        if !id.starts_with("/dev/video") {
            return Err(AvError::Source(format!("\"{id}\" isn't a camera")));
        }
        let open = |asked: bool| {
            let mut input: Vec<String> = vec!["-f".into(), "v4l2".into()];
            if asked {
                input.extend(crate::engine::camera_args(spec));
            }
            input.extend(["-i".into(), id.to_string()]);
            Live::start(&input, spec.size.unwrap_or((1920, 1080)), spec.fps.unwrap_or(60), None)
        };
        // A size or rate the camera can't do: its own instead.
        let live =
            open(true).or_else(|e| if spec.size.is_some() || spec.fps.is_some() { open(false) } else { Err(e) })?;
        Ok(Capture { live: Some(live), sound: None })
    }

    /// A microphone by its PulseAudio name ("default" or empty: the system's).
    pub fn microphone(id: &str) -> Result<Self, AvError> {
        let dev = if id.is_empty() { "default" } else { id };
        let input = vec!["-f".into(), "pulse".into(), "-i".into(), dev.to_string()];
        Ok(Capture { live: None, sound: Some(LiveSound::start(&input)?) })
    }

    /// The newest picture and when it came (taken).
    pub fn take_frame(&self) -> Option<(Picture, u64)> {
        self.live.as_ref()?.take()
    }

    pub fn take_sound(&self) -> Vec<(Vec<f32>, u64)> {
        self.sound.as_ref().map(LiveSound::take_sound).unwrap_or_default()
    }

    /// The same, for the sound pump to take from its own thread.
    pub fn sound_drain(&self) -> Option<crate::sound_pump::SoundDrain> {
        self.sound.as_ref().map(LiveSound::sound_drain)
    }

    /// Pictures (a camera) or sound pieces (a microphone) received so far.
    pub fn received(&self) -> u64 {
        match (&self.live, &self.sound) {
            (Some(l), _) => l.frames(),
            (None, Some(s)) => s.received(),
            (None, None) => 0,
        }
    }

    /// A camera sends all the time (a microphone here has no count to watch).
    pub fn steady(&self) -> bool {
        self.live.is_some()
    }

    /// Why FFmpeg ended, if it did.
    pub fn ended(&self) -> Option<String> {
        match (&self.live, &self.sound) {
            (Some(l), _) => l.ended(),
            (None, Some(s)) => s.ended(),
            (None, None) => None,
        }
    }

    /// V4L2/PulseAudio has no separate suspended-interruption state.
    pub fn interrupted(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_sources_without_monitors() {
        let text = "0\talsa_output.pci-0000_00_1f.3.analog-stereo.monitor\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED\n\
                    1\talsa_input.usb-Blue_Yeti-00.analog-stereo\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n";
        let d = parse_sources(text);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].id, "alsa_input.usb-Blue_Yeti-00.analog-stereo");
        assert!(parse_sources("").is_empty());
    }

    #[test]
    fn microphones_go_by_the_names_people_know() {
        let text = "Source #50\n\tState: SUSPENDED\n\tName: alsa_output.usb-KREO.analog-stereo.monitor\n\
                    \tDescription: Monitor of KREO KAST Analog Stereo\n\
                    Source #51\n\tName: alsa_input.usb-KREO.analog-stereo\n\tDescription: KREO KAST Analog Stereo\n\
                    \tProperties:\n\t\tdevice.description = \"KREO KAST\"\n\
                    Source #52\n\tName: alsa_input.pci-0000_00_1f.3.analog-stereo\n";
        let d = parse_long_sources(text);
        assert_eq!(
            d,
            vec![
                Device { id: "alsa_input.usb-KREO.analog-stereo".into(), name: "KREO KAST Analog Stereo".into() },
                Device {
                    id: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
                    name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into()
                },
            ]
        );
        assert!(parse_long_sources("").is_empty());
    }

    #[test]
    fn cameras_are_their_main_nodes() {
        let dir = std::env::temp_dir().join(format!("ferrocore-v4l-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (node, name, index) in
            [("video0", "Logitech C920", "0"), ("video1", "Logitech C920", "1"), ("video2", "OBS Cam", "0")]
        {
            let d = dir.join(node);
            let made = std::fs::create_dir_all(&d)
                .and_then(|()| std::fs::write(d.join("name"), format!("{name}\n")))
                .and_then(|()| std::fs::write(d.join("index"), index));
            assert!(made.is_ok());
        }
        let c = cameras_in(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            c,
            vec![
                Device { id: "/dev/video0".into(), name: "Logitech C920".into() },
                Device { id: "/dev/video2".into(), name: "OBS Cam".into() },
            ]
        );
    }

    #[test]
    fn only_video_devices_are_cameras() {
        assert!(Capture::camera(&"-f lavfi".into()).is_err());
        assert!(Capture::camera(&"/etc/passwd".into()).is_err());
    }

    #[test]
    fn microphone_capture_counts_received_sound_pieces() {
        let silent = Capture { live: None, sound: Some(LiveSound::from_pcm_stream_for_test(&[])) };
        assert_eq!(silent.received(), 0);
        assert!(!silent.steady());

        let stream = vec![0u8; crate::ffsrc::PIECE * 2 * 4 * 2];
        let mic = Capture { live: None, sound: Some(LiveSound::from_pcm_stream_for_test(&stream)) };
        assert_eq!(mic.received(), 2);
        assert!(!mic.steady());
        assert_eq!(mic.take_sound().len(), 2);
    }
}
