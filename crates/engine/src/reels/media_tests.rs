use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::clips::jobs::{JobState, JobView};
use crate::reels::doc::Rect;
use crate::studio_host::{Said, StudioHost, StudioSettings, StudioStatus, Transcribe};

#[derive(Debug, Default)]
struct Fake {
    faces_never_answer: bool,
    /// More words than a document holds, the last one first.
    too_many_words: bool,
}

#[async_trait::async_trait]
impl StudioHost for Fake {
    async fn status(&self) -> StudioStatus {
        Default::default()
    }
    async fn start(&self) -> Result<StudioStatus, String> {
        Err("n/a".into())
    }
    async fn stop(&self) -> Result<StudioStatus, String> {
        Err("n/a".into())
    }
    async fn kinds(&self) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn options(&self, _kind: String) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn preview(&self, _rect: Option<crate::studio_host::PreviewRect>) -> Result<(), String> {
        Ok(())
    }
    async fn defaults(&self, _kind: String) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn act(&self, _act: crate::studio_host::StudioAct) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn settings(&self) -> StudioSettings {
        Default::default()
    }
    async fn set_settings(&self, _s: StudioSettings) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn record(&self, _on: bool) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn record_pause(&self, _on: bool) -> Result<(), String> {
        Ok(())
    }
    async fn monitoring(&self) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn stream_start(&self, _s: String, _k: String, _t: Vec<(u32, u32, u32)>) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn stream_stop(&self) -> Result<(), String> {
        Ok(())
    }
    async fn stream_stats(&self) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn obs_collections(&self) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn import_obs(&self, _id: String) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn faces(&self, pictures: Vec<Vec<u8>>, _w: u32, _h: u32) -> Result<Vec<Vec<Rect>>, String> {
        if self.faces_never_answer {
            std::future::pending::<()>().await;
        }
        Ok(pictures.iter().map(|_| vec![Rect { x: 0.84, y: 0.78, w: 0.06, h: 0.1 }]).collect())
    }
    async fn transcribe(&self, _sound: Vec<f32>, how: Transcribe) -> Result<Vec<Said>, String> {
        assert!(how.words);
        if self.too_many_words {
            let at = |i: u64| Said { start_ms: i, end_ms: i + 1, text: "go".into() };
            return Ok((0..2_100).rev().map(at).collect());
        }
        let say = |i: u64, t: &str| Said { start_ms: i * 400, end_ms: i * 400 + 300, text: t.into() };
        Ok(["ok", "so", "no", "way", "that", "worked!"].iter().enumerate().map(|(i, t)| say(i as u64, t)).collect())
    }
}

fn ffmpeg_here() -> Option<PathBuf> {
    let set = std::env::var_os("FERROCAST_FFMPEG").map(PathBuf::from).filter(|p| p.is_file());
    let found = set.or_else(crate::golive::find_ffmpeg);
    if found.is_none() {
        eprintln!("SKIPPED: no ffmpeg on this machine");
    }
    found
}

fn run(ffmpeg: &Path, args: &[&str], out: &Path) {
    let o = std::process::Command::new(ffmpeg).args(["-v", "error", "-y"]).args(args).arg(out).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

async fn engine() -> (Engine, tempfile::TempDir, tempfile::TempDir) {
    let (data, clips) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let e = Engine::start_with_memory_secrets(data.path()).await.unwrap();
    e.set_clips_folder_for_test(Some(clips.path().to_path_buf()));
    (e, data, clips)
}

async fn finish(e: &Engine, job: JobView) -> JobView {
    for _ in 0..600 {
        let v = e.clip_job(&job.id).unwrap();
        if !matches!(v.state, JobState::Queued | JobState::Running) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the job never ended");
}

async fn good(e: &Engine, job: JobView) -> JobView {
    let v = finish(e, job).await;
    assert_eq!(v.state, JobState::Done, "{:?}", v.error);
    v
}

/// The whole way: a recording, its loud moment found, watched small, and made into a video.
#[tokio::test(flavor = "multi_thread")]
async fn a_recording_becomes_a_finished_reel() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, clips) = engine().await;
    e.set_studio_host(Arc::new(Fake::default()));
    crate::speech_model::fake_model_for_test(&e, "small");
    // 80 quiet seconds with four loud ones in them.
    let sound = "sine=f=300:r=48000:d=80,volume='if(between(t,50,54),0.9,0.01)':eval=frame";
    let args = ["-f", "lavfi", "-i", "testsrc2=s=1280x720:r=30:d=80", "-f", "lavfi", "-i", sound];
    let args = [&args[..], &["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-c:a", "aac"]].concat();
    run(&ffmpeg, &args, &clips.path().join("Stream.mp4"));

    good(&e, e.find_reels("Stream.mp4", None).await.unwrap()).await;
    let list = e.reels().await.unwrap().reels;
    let best = list.iter().max_by_key(|r| r.score).unwrap();
    let at = best.source.as_ref().unwrap().at;
    assert!(at < 50_000 && at + best.dur > 54_000, "{best:?}");
    assert_eq!(best.title, "No way that worked!");
    let reel = e.reel(&best.id).await.unwrap();
    let c = reel.doc.captions.as_ref().unwrap();
    assert_eq!(c.words.len(), 6);
    // The webcam in the corner is in its own pane.
    assert_eq!(reel.doc.main[0].layout.panes.len(), 2);
    assert!(reel.doc.main[0].layout.panes[1].crop.x > 0.7);

    // The same recording again brings nothing twice.
    let again = finish(&e, e.find_reels("Stream.mp4", None).await.unwrap()).await;
    assert_eq!(again.state, JobState::Failed);
    assert_eq!(e.reels().await.unwrap().reels.len(), list.len());

    let id = &best.id;
    good(&e, e.make_reel_proxy(id).await.unwrap()).await;
    let view = e.reel_proxy(id).await.unwrap();
    let (media, p) = view.media.iter().next().unwrap();
    assert!(p.from <= at && p.to >= at + best.dur && (p.w, p.h) == (1280, 720), "{p:?} {best:?}");
    let small = probe_file(&ffmpeg, &e.reel_proxy_file(id, media).await.unwrap()).await.unwrap();
    assert!(small.duration_ms.unwrap().abs_diff(p.to - p.from) < 150 && small.has_audio, "{small:?} {p:?}");
    assert!(e.reel_proxy_file(id, "../x").await.is_err());

    let peaks = e.reel_peaks(id, media).await.unwrap();
    assert_eq!(peaks.from, p.from);
    let loud = |ms: Ms| peaks.peaks[((ms - peaks.from) as usize * PEAK_RATE) / 1000];
    assert!(loud(52_000) > 8 * loud(47_000).max(1), "{} {}", loud(52_000), loud(47_000));

    assert!(e.reel_thumbnail(id).await.unwrap().starts_with("data:image/png;base64,"));
    if !crate::clips::edit::ffmpeg_can_draw_captions(&ffmpeg).await {
        // Said plainly, not as a filter that isn't there.
        let told = |r| matches!(r, Err(EngineError::Refused { code: "ffmpeg_no_captions", .. }));
        assert!(told(e.reel_frame(id, 0).await.map(drop)));
        assert!(told(e.export_reel(id, ExportReq::default()).await.map(drop)));
        eprintln!("SKIPPED the export: this ffmpeg can't draw text");
        return;
    }
    assert!(e.reel_frame(id, 999_999).await.unwrap().len() > 1_000);

    let req = ExportReq { height: Some(1280), ..Default::default() };
    let done = good(&e, e.export_reel(id, req).await.unwrap()).await;
    assert_eq!(done.output.as_deref(), Some("No way that worked!.mp4"));
    let out = probe_file(&ffmpeg, &clips.path().join("No way that worked!.mp4")).await.unwrap();
    assert_eq!((out.width, out.height, out.has_audio), (Some(720), Some(1280), true));
    assert!(out.duration_ms.unwrap().abs_diff(best.dur) < 120, "{out:?} {}", best.dur);
    assert_eq!(e.reel(id).await.unwrap().summary.exported.as_deref(), Some("No way that worked!.mp4"));
    let odd = ExportReq { height: Some(999), ..Default::default() };
    assert!(e.export_reel(id, odd).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn own_files_are_known_by_their_bytes() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, tmp) = engine().await;
    let dir = tmp.path();
    run(&ffmpeg, &["-f", "lavfi", "-i", "color=red:s=64x32", "-frames:v", "1"], &dir.join("a.png"));
    run(&ffmpeg, &["-f", "lavfi", "-i", "sine=d=2", "-c:a", "flac"], &dir.join("s.flac"));
    // Uploads come under a name that says nothing.
    let add = |file: &str, name: &'static str| {
        let from = dir.join("upload.tmp");
        std::fs::copy(dir.join(file), &from).unwrap();
        let e = e.clone();
        async move { e.add_reel_media(&from, name).await }
    };
    let png = add("a.png", "../../My logo.exe").await.unwrap();
    assert_eq!((png.name.as_str(), png.kind, png.w, png.h), ("My logo", ImportKind::Image, Some(64), Some(32)));
    assert!(png.id.ends_with(".png"));
    let s = add("s.flac", "horn.flac").await.unwrap();
    assert!(s.id.ends_with(".m4a") && s.dur.unwrap().abs_diff(2_000) < 100, "{s:?}");
    std::fs::write(dir.join("Mukta"), MUKTA).unwrap();
    let f = add("Mukta", "m.ttf").await.unwrap();
    assert_eq!(f.family.as_deref(), Some("Mukta"));
    assert!(f.size.unwrap().units_per_em > 0);

    std::fs::write(dir.join("x.svg"), "<svg onload=alert(1)>").unwrap();
    assert!(matches!(add("x.svg", "x.png").await, Err(EngineError::Refused { status: 415, .. })));
    std::fs::write(dir.join("cut.png"), b"\x89PNG\r\n\x1a\nnothing").unwrap();
    assert!(matches!(add("cut.png", "x.png").await, Err(EngineError::Refused { status: 422, .. })));

    let all = e.reel_media().await.unwrap();
    assert_eq!(all.len(), 3);
    assert!(e.reel_media_file(&png.id).await.is_ok());
    for bad in ["../a.png", "nope.png", "/etc/passwd"] {
        assert!(e.reel_media_file(bad).await.is_err(), "{bad}");
    }
    let json = png.id.replace(".png", ".json");
    assert!(e.reel_media_file(&json).await.is_err());

    // Not while a reel uses it.
    let bin = tempfile::tempdir().unwrap();
    e.reel_store().set_trash_for_test(bin.path().to_path_buf());
    let mut doc: ReelDoc =
        serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/full.json")).unwrap();
    doc.captions.as_mut().unwrap().style.font = FontRef { kind: FontKind::Import, name: f.id.clone() };
    let reel = e.create_reel(doc).await.unwrap().summary.id;
    let err = e.remove_reel_media(&f.id).await.unwrap_err();
    assert!(matches!(err, EngineError::Refused { status: 409, code: "file_in_use", .. }), "{err:?}");
    assert!(e.reel_media_file(&f.id).await.is_ok());
    e.delete_reel(&reel).await.unwrap();
    e.remove_reel_media(&f.id).await.unwrap();
    e.remove_reel_media(&png.id).await.unwrap();
    assert!(bin.path().join(&png.id).exists(), "in the Trash, not gone");
    assert_eq!(e.reel_media().await.unwrap().len(), 1);
    assert!(e.remove_reel_media("../a.png").await.is_err());
}

#[test]
fn the_built_in_fonts_are_what_they_are_called() {
    for (bytes, name) in [(MUKTA, "Mukta"), (ANTON, "Anton")] {
        let (_, families) = crate::fonts::detect_font_format(bytes).unwrap();
        assert!(families.iter().any(|f| f == name), "{name}: {families:?}");
        assert!(font_size(bytes).is_some());
    }
    assert_eq!(font_size(&MUKTA[..40]), None);
    assert_eq!(font_size(b""), None);
}

/// libass must take the file it was given, or a reel gets whatever font the system has.
#[tokio::test]
async fn every_built_in_font_is_found_by_its_name_when_text_is_drawn() {
    assert_eq!(ass_name(MUKTA).as_deref(), Some("Mukta ExtraBold"));
    assert_eq!(ass_name(ANTON).as_deref(), Some("Anton Regular"));
    assert_eq!(ass_name(&MUKTA[..200]), None);
    assert_eq!(ass_name(b"OTTO"), None);
    let Some(ffmpeg) = std::env::var_os("FERROCAST_TEST_FFMPEG") else { return };
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("fonts")).unwrap();
    for (bytes, file) in [(MUKTA, "Mukta-ExtraBold"), (ANTON, "Anton-Regular")] {
        std::fs::write(dir.path().join("fonts/f0.ttf"), bytes).unwrap();
        let ass = format!(
            "[Script Info]\nPlayResX: 320\nPlayResY: 80\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, Bold\n\
             Style: a,{},40,0\n[Events]\nFormat: Start, End, Style, Text\nDialogue: 0:00:00.00,0:00:05.00,a,NEET ok\n",
            ass_name(bytes).unwrap()
        );
        std::fs::write(dir.path().join("t.ass"), ass).unwrap();
        let out = hidden(Path::new(&ffmpeg))
            .current_dir(dir.path())
            .args(["-hide_banner", "-nostdin", "-f", "lavfi", "-i", "color=s=320x80:d=0.1"])
            .args(["-vf", "ass=t.ass:fontsdir=fonts", "-frames:v", "1", "-f", "null", "-"])
            .output()
            .await
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.lines().any(|l| l.contains("fontselect") && l.trim_end().ends_with(file)), "{said}");
    }
}

#[test]
fn names_and_sizes() {
    assert_eq!(export_name("What?! A shot: 1/2."), "What ! A shot 1 2");
    assert_eq!(export_name("..."), "Reel");
    assert_eq!(export_name("CON"), "Reel");
    assert!(export_name(&"क".repeat(300)).len() <= 150);
    assert_eq!(small(1920, 1080), (1280, 720));
    assert_eq!(small(1080, 1920), (720, 1280));
    assert_eq!(small(640, 360), (640, 360));
}

fn code(e: EngineError) -> &'static str {
    match e {
        EngineError::Refused { code, .. } | EngineError::Missing { code, .. } => code,
        other => panic!("{other:?}"),
    }
}

/// 80 quiet seconds with four loud ones in them.
fn stream(ffmpeg: &Path, out: &Path) {
    let sound = "sine=f=300:r=48000:d=80,volume='if(between(t,50,54),0.9,0.01)':eval=frame";
    let args = ["-f", "lavfi", "-i", "testsrc2=s=640x360:r=30:d=80", "-f", "lavfi", "-i", sound];
    let args = [&args[..], &["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-c:a", "aac"]].concat();
    run(ffmpeg, &args, out);
}

/// A reel of the first two seconds of `clip`.
fn short_reel(clip: MediaRef) -> ReelDoc {
    let m = crate::reels::find::Moment { start: 0, end: 2_000, score: 0, why: Vec::new() };
    let mut doc = crate::reels::draft::reel("a.mp4", &m, (640, 360), 30.0, None).doc;
    doc.media.insert("rec".into(), clip);
    doc
}

fn clip_ref(name: &str) -> MediaRef {
    MediaRef { kind: MediaKind::Clip, name: name.into() }
}

/// Keeps the one job place taken until the sender is used or dropped.
fn hold_queue(e: &Engine) -> (tokio::sync::oneshot::Sender<()>, JobView) {
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    let job = e.start_clip_job(JobKind::Trim, "hold".into(), |_| async move {
        let _ = wait.await;
        Ok(Made { output: None })
    });
    (go, job)
}

#[test]
fn a_video_box_has_a_real_size() {
    assert_eq!(sniff(b"\0\0\0\x20ftypisom").map(|k| k.1), Some("mp4"));
    assert_eq!(sniff(b"\0\0\0\x14ftypqt  ").map(|k| k.1), Some("mov"));
    assert_eq!(sniff(b"RIFFftypAVI LIST"), None);
    assert_eq!(sniff(b"<!--ftypM4A -->"), None);
    assert_eq!(sniff(b"\0\0\0\x0fftypisom"), None);
}

#[test]
fn a_small_copy_stays_inside_its_file() {
    assert_eq!(proxy_span((20_000, 30_000), Some(100_000)), (5_000, 45_000));
    assert_eq!(proxy_span((20_000, 30_000), Some(5_000)), (0, 5_000));
    assert_eq!(proxy_span((Ms::MAX, Ms::MAX), None).1, Ms::MAX);
    assert!(small(u32::MAX, 100).0 >= u32::MAX - 1);
    assert_ne!(proxy_name("Cam").to_lowercase(), proxy_name("cam").to_lowercase());
}

#[tokio::test(start_paused = true)]
async fn a_waveform_is_read_as_it_comes_and_has_an_end() {
    use tokio::io::AsyncWriteExt;
    let endless = tokio::io::repeat(0x40);
    assert_eq!(read_peaks(endless, 3, LIMIT).await, Some(vec![50; 3]));
    let (mut to, from) = tokio::io::duplex(64);
    to.write_all(&[0; 10]).await.unwrap();
    assert_eq!(read_peaks(from, 100, LIMIT).await, None, "nothing more comes");
    drop(to);
}

#[cfg(unix)]
#[tokio::test]
async fn a_waveform_of_a_failed_ffmpeg_is_an_error() {
    let mut cmd = hidden(Path::new("/bin/sh"));
    cmd.args(["-c", "printf abcd; exit 1"]);
    assert_eq!(code(peaks_of(cmd, 100, LIMIT).await.unwrap_err()), "sound_unreadable");
}

#[tokio::test]
async fn a_sound_too_long_to_keep_is_refused_not_cut() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (flac, out) = (dir.path().join("s.flac"), dir.path().join("s.m4a"));
    run(&ffmpeg, &["-f", "lavfi", "-i", "sine=d=20", "-c:a", "flac"], &flac);
    let cut = to_m4a(&ffmpeg, &flac, InputFormat::Flac, &out, 20_000).await;
    assert_eq!(cut.map(drop).map_err(code), Err("too_large"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "nothing is left");
    let kept = to_m4a(&ffmpeg, &flac, InputFormat::Flac, &out, MAX_IMPORT).await.unwrap();
    assert!(out.exists());
    drop(kept);
    assert!(!out.exists(), "not kept without its description");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_goes_away_leaves_no_half_made_sound() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, data, tmp) = engine().await;
    let flac = tmp.path().join("s.flac");
    run(&ffmpeg, &["-f", "lavfi", "-i", "sine=d=900", "-c:a", "flac"], &flac);
    let media = data.path().join("reels/media");
    let files = {
        let media = media.clone();
        move || std::fs::read_dir(&media).map_or(0, |d| d.count())
    };
    let add = tokio::spawn({
        let e = e.clone();
        async move { e.add_reel_media(&flac, "s").await }
    });
    while files() == 0 {
        assert!(!add.is_finished(), "it ended before anything could be seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    add.abort();
    assert!(add.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(files(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_is_drawn_is_needed_and_it_is_the_right_kind() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, clips) = engine().await;
    stream(&ffmpeg, &clips.path().join("a.mp4"));
    let mut doc = short_reel(clip_ref("a.mp4"));
    let captions = doc.captions.as_mut().unwrap();
    captions.style.font = FontRef { kind: FontKind::Pack, name: "essentials/fonts/gone.ttf".into() };
    captions.on = false;
    assert!(e.resolve_reel(&ffmpeg, &doc).await.unwrap().fonts.is_empty());

    let png = clips.path().join("p.png");
    run(&ffmpeg, &["-f", "lavfi", "-i", "color=red:s=64x32", "-frames:v", "1"], &png);
    let added = e.add_reel_media(&png, "p").await.unwrap().id;
    let captions = doc.captions.as_mut().unwrap();
    captions.style.font = FontRef { kind: FontKind::Import, name: added.clone() };
    captions.on = true;
    captions.words = vec![crate::reels::doc::Word { at: 0, end: 500, text: "hi".into(), key: false, line: None }];
    assert_eq!(code(e.resolve_reel(&ffmpeg, &doc).await.unwrap_err()), "bad_font");

    doc.captions = None;
    doc.main[0].colour = Some(crate::reels::doc::Colour {
        look: Some(MediaRef { kind: MediaKind::Import, name: added }),
        amount: 100.0,
        brightness: 0.0,
        contrast: 0.0,
        saturation: 0.0,
        warmth: 0.0,
    });
    assert_eq!(code(e.resolve_reel(&ffmpeg, &doc).await.unwrap_err()), "bad_lut");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sound_saved_as_mp4_is_a_sound() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, clips) = engine().await;
    let file = clips.path().join("voice.mp4");
    run(&ffmpeg, &["-f", "lavfi", "-i", "sine=d=2", "-c:a", "aac"], &file);
    let made = e.add_reel_media(&file, "voice.mp4").await.unwrap();
    assert_eq!(made.kind, ImportKind::Sound);
    assert!(made.id.ends_with(".m4a") && made.dur.is_some_and(|d| d.abs_diff(2000) < 100), "{made:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn small_copies_are_whole_or_not_listed() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, data, clips) = engine().await;
    stream(&ffmpeg, &clips.path().join("a.mp4"));
    let id = e.create_reel(short_reel(clip_ref("a.mp4"))).await.unwrap().summary.id;
    good(&e, e.make_reel_proxy(&id).await.unwrap()).await;
    let copy = e.reel_proxy_file(&id, "rec").await.unwrap();
    // Cleaned away: no longer listed, and made again when asked.
    std::fs::remove_file(&copy).unwrap();
    assert!(!e.reel_proxy(&id).await.unwrap().media.contains_key("rec"));
    good(&e, e.make_reel_proxy(&id).await.unwrap()).await;
    assert!(copy.is_file() && e.reel_proxy(&id).await.unwrap().media.contains_key("rec"));

    // Deleted while its job waits: nothing is left behind.
    let (go, hold) = hold_queue(&e);
    let job = e.make_reel_proxy(&id).await.unwrap();
    e.reel_store().set_trash_for_test(clips.path().to_path_buf());
    e.delete_reel(&id).await.unwrap();
    go.send(()).unwrap();
    finish(&e, hold).await;
    finish(&e, job).await;
    assert!(!data.path().join("reels/proxy").join(&id).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_video_has_an_empty_waveform() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, clips) = engine().await;
    let args = ["-f", "lavfi", "-i", "testsrc2=s=640x360:d=3", "-c:v", "libx264", "-pix_fmt", "yuv420p"];
    run(&ffmpeg, &args, &clips.path().join("a.mp4"));
    let id = e.create_reel(short_reel(clip_ref("a.mp4"))).await.unwrap().summary.id;
    assert_eq!(e.reel_peaks(&id, "rec").await.unwrap().peaks, Vec::<u8>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn finding_can_be_cancelled_while_faces_are_looked_for() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, clips) = engine().await;
    e.set_studio_host(Arc::new(Fake { faces_never_answer: true, ..Fake::default() }));
    stream(&ffmpeg, &clips.path().join("Stream.mp4"));
    let job = e.find_reels("Stream.mp4", None).await.unwrap();
    // Past the sound, into the looking.
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    assert_eq!(e.clip_job(&job.id).unwrap().state, JobState::Running);
    e.cancel_clip_job(&job.id).unwrap();
    let v = tokio::time::timeout(Duration::from_secs(5), finish(&e, job)).await.expect("the cancel was ignored");
    assert_eq!(v.state, JobState::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
async fn found_words_are_in_order_and_no_more_than_a_reel_holds() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, clips) = engine().await;
    e.set_studio_host(Arc::new(Fake { too_many_words: true, ..Fake::default() }));
    crate::speech_model::fake_model_for_test(&e, "small");
    stream(&ffmpeg, &clips.path().join("Stream.mp4"));
    good(&e, e.find_reels("Stream.mp4", None).await.unwrap()).await;
    let id = e.reels().await.unwrap().reels[0].id.clone();
    assert_eq!(e.reel(&id).await.unwrap().doc.captions.unwrap().words.len(), 2_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn words_are_heard_in_an_added_video_too() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, clips) = engine().await;
    e.set_studio_host(Arc::new(Fake::default()));
    crate::speech_model::fake_model_for_test(&e, "small");
    let file = clips.path().join("a.mp4");
    stream(&ffmpeg, &file);
    let added = e.add_reel_media(&file, "a").await.unwrap().id;
    let clip = MediaRef { kind: MediaKind::Import, name: added };
    let id = e.create_reel(short_reel(clip)).await.unwrap().summary.id;
    good(&e, e.make_reel_words(&id).await.unwrap()).await;
    assert!(!e.reel_words(&id).await.unwrap().is_empty());
}

/// The whole way a font goes: found, staged, named in the subtitle file.
#[tokio::test(flavor = "multi_thread")]
async fn the_subtitle_file_names_each_font_by_its_full_name() {
    let Some(ffmpeg) = ffmpeg_here() else { return };
    let (e, _data, tmp) = engine().await;
    let font = tmp.path().join("upload.part");
    std::fs::write(&font, MUKTA).unwrap();
    let added = e.add_reel_media(&font, "mine.ttf").await.unwrap().id;
    stream(&ffmpeg, &tmp.path().join("a.mp4"));
    let mut doc = short_reel(clip_ref("a.mp4"));
    doc.captions = None;
    for (kind, name) in [(FontKind::Builtin, "Mukta".to_string()), (FontKind::Import, added)] {
        let mut style = crate::reels::draft::reel(
            "a.mp4",
            &crate::reels::find::Moment { start: 0, end: 2_000, score: 0, why: Vec::new() },
            (640, 360),
            30.0,
            None,
        )
        .doc
        .captions
        .unwrap()
        .style;
        style.font = FontRef { kind, name };
        doc.texts = vec![crate::reels::doc::TextItem {
            id: "t".into(),
            lane: 0,
            at: 0,
            dur: 1_000,
            text: "Hi".into(),
            style,
            place: crate::reels::doc::Place { x: 540.0, y: 400.0, scale: 1.0, rotation: 0.0 },
            align: crate::reels::doc::Align::Center,
            enter: crate::reels::doc::TextAnim::None,
            enter_dur: 0,
            exit: crate::reels::doc::TextAnim::None,
            exit_dur: 0,
        }];
        let mut inputs = ResolvedInputs::default();
        inputs.fonts.insert(font_key(&doc.texts[0].style.font), e.reel_font(&doc.texts[0].style.font).await.unwrap());
        let work = tempfile::tempdir().unwrap();
        crate::reels::export::stage_assets(&doc, &inputs, work.path()).await.unwrap();
        let ass = std::fs::read_to_string(work.path().join("subs.ass")).unwrap();
        assert!(ass.contains("Style: T0,Mukta ExtraBold,"), "{kind:?}: {ass}");
    }

    // A name that would split the style line is not written into it.
    let mut odd = MUKTA.to_vec();
    let wide = |s: &str| s.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
    let (was, now) = (wide("Mukta"), wide(",ukta"));
    let mut at = 0;
    while let Some(i) = odd[at..].windows(was.len()).position(|w| w == was) {
        odd[at + i..at + i + was.len()].copy_from_slice(&now);
        at += i + was.len();
    }
    let path = tmp.path().join("odd.ttf");
    std::fs::write(&path, odd).unwrap();
    let mut inputs = ResolvedInputs::default();
    let odd_font = ResolvedFont { family: String::new(), path: Some(path) };
    inputs.fonts.insert(font_key(&doc.texts[0].style.font), odd_font);
    let work = tempfile::tempdir().unwrap();
    let refused = crate::reels::export::stage_assets(&doc, &inputs, work.path()).await;
    assert_eq!(refused.map(drop).map_err(code), Err("bad_font"));
}

/// Only the engine's own record tells a finished reel from a recording of the same name.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_reel_is_listed_as_an_edit() {
    use crate::clips::ClipKind;
    let Some(ffmpeg) = ffmpeg_here() else { return };
    if !crate::clips::edit::ffmpeg_can_draw_captions(&ffmpeg).await {
        return;
    }
    let (e, _data, clips) = engine().await;
    stream(&ffmpeg, &clips.path().join("Stream night.mp4"));
    let mut doc = short_reel(clip_ref("Stream night.mp4"));
    doc.title = "Stream night".into();
    let id = e.create_reel(doc).await.unwrap().summary.id;
    let mut made = Vec::new();
    for _ in 0..2 {
        let done = good(&e, e.export_reel(&id, ExportReq::default()).await.unwrap()).await;
        made.push(done.output.unwrap());
    }
    let kinds = async || {
        let all = e.clips(None).await.unwrap();
        all.into_iter().map(|c| (c.id, c.kind)).collect::<std::collections::BTreeMap<_, _>>()
    };
    let check = |k: &std::collections::BTreeMap<String, ClipKind>| {
        assert_eq!(k["Stream night.mp4"], ClipKind::Recording);
        assert!(made.iter().all(|m| k[m] == ClipKind::Edit), "{k:?}");
    };
    check(&kinds().await);
    e.reel_store().set_trash_for_test(clips.path().join("bin"));
    std::fs::create_dir(clips.path().join("bin")).unwrap();
    e.delete_reel(&id).await.unwrap();
    check(&kinds().await);
    assert_eq!(e.rename_clip(&made[0], "Best bit").await.unwrap().kind, ClipKind::Edit);
    assert_eq!(kinds().await["Best bit.mp4"], ClipKind::Edit);
}

#[test]
fn a_small_copy_covers_the_sound_that_was_taken_out() {
    let mut doc: ReelDoc =
        serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/tracks.json")).unwrap();
    let main = doc.main[0].media.clone();
    let voice = doc.audio.iter_mut().find(|a| a.voice).unwrap();
    // Pulled 20 s earlier than any part, 2 s of it at twice the speed.
    (voice.start, voice.dur, voice.speed) = (40_000, 2_000, 2.0);
    assert_eq!(used_parts(&doc)[&main].0, 40_000);
    let voice = doc.audio.iter_mut().find(|a| a.voice).unwrap();
    voice.start = 90_000;
    assert_eq!(used_parts(&doc)[&main].1, 94_000);

    let voice = doc.audio.iter_mut().find(|a| a.voice).unwrap();
    voice.media = "own".into();
    doc.media.insert("own".into(), MediaRef { kind: MediaKind::Import, name: "voice.m4a".into() });
    assert!(!used_parts(&doc).contains_key("own"), "no picture, no copy");
}
