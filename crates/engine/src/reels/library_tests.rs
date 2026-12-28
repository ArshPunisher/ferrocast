use super::*;
use crate::clips::jobs::hidden;

fn w(at: Ms, text: &str) -> Word {
    Word { at, end: at + 200, text: text.into(), key: false, line: None }
}

#[test]
fn a_title_is_what_was_said() {
    let line = |s: &str| title_of(&s.split(' ').enumerate().map(|(i, t)| w(i as u64 * 200, t)).collect::<Vec<_>>());
    assert_eq!(line("so I was here and no way he hit that").as_deref(), Some("No way he hit that"));
    assert_eq!(line("ok wait. he is behind me").as_deref(), Some("Ok wait"));
    assert_eq!(line("अरे भाई क्या शॉट था").as_deref(), Some("क्या शॉट था"));
    assert_eq!(title_of(&[]), None);
    let long = "supercalifragilistic ".repeat(9);
    assert!(line(long.trim()).unwrap().chars().count() <= 48);
}

#[test]
fn words_follow_the_speed_and_stay_in_their_part() {
    let s = |a, b| Said { start_ms: a, end_ms: b, text: "hey".into() };
    let words = on_timeline(&[s(0, 400), s(1_000, 1_400), s(5_000, 5_400)], 3_000, 1_000, 2.0);
    assert_eq!(words.iter().map(|w| (w.at, w.end)).collect::<Vec<_>>(), vec![(3_000, 3_200), (3_500, 3_700)]);
}

#[test]
fn levels_are_dbfs() {
    assert!((level(&[1.0, -1.0]) - 0.0).abs() < 0.01);
    assert!((level(&[0.1, -0.1]) + 20.0).abs() < 0.01);
    assert_eq!(level(&[0.0; 8]), -120.0);
    assert_eq!(level(&[]), -120.0);
}

#[test]
fn seconds_for_ffmpeg() {
    assert_eq!((secs(0), secs(61_005)), ("0.000".to_string(), "61.005".to_string()));
}

#[tokio::test(start_paused = true)]
async fn a_recording_is_read_to_a_limit_and_not_waited_on_for_ever() {
    use tokio::io::AsyncWriteExt;
    let stall = Duration::from_secs(5);
    assert_eq!(read_levels(tokio::io::repeat(0), 7, stall, |_| {}).await.unwrap().len(), 7);
    let (mut to, from) = tokio::io::duplex(64);
    to.write_all(&[0; 10]).await.unwrap();
    assert_eq!(read_levels(from, 100, stall, |_| {}).await, None);
    drop(to);
}

/// ffmpeg that has given all its sound and then hangs can still be stopped, and gives up by itself.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_that_hangs_on_leaving_is_stopped() {
    use crate::clips::jobs::JobState;
    let data = tempfile::tempdir().unwrap();
    let e = Engine::start_with_memory_secrets(data.path()).await.unwrap();
    for (stall, cancel, ends) in [(60, true, JobState::Cancelled), (1, false, JobState::Failed)] {
        let job = e.start_clip_job(JobKind::Find, "levels".into(), move |ctx| async move {
            let mut cmd = hidden(Path::new("/bin/sh"));
            cmd.args(["-c", "exec >&-; exec sleep 30"]);
            ctx.levels_from(cmd, 1_000, 100, Duration::from_secs(stall)).await?;
            Ok(Made { output: None })
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        if cancel {
            e.cancel_clip_job(&job.id).unwrap();
        }
        for _ in 0..100 {
            if e.clip_job(&job.id).unwrap().state == ends {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(e.clip_job(&job.id).unwrap().state, ends);
    }
}
