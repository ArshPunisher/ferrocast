//! The headless server stops cleanly on SIGINT (Ctrl+C) and SIGTERM (a service manager's stop):
//! its "running" notes are removed, so the next start is not read as a crash and answered with
//! Safe Mode.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn scratch(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("fc-headless-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    dir
}

/// Starts the server on `dir` and waits until it says it is running.
fn start(dir: &Path) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrocast-headless"))
        .arg("--data")
        .arg(dir)
        .args(["--port", "0"])
        // No real relay to call from a test.
        .env("FERROCAST_RELAY_URL", "http://127.0.0.1:9")
        .env("RUST_LOG", "warn")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("can't start the server: {e}"));
    let out = child.stdout.take().unwrap_or_else(|| panic!("no stdout"));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) if line.contains("Ferrocast is running") => break,
            Ok(_) => {}
            Err(_) => {
                let _ = child.kill();
                panic!("the server did not say it was running");
            }
        }
    }
    // Keep reading so the server never blocks on a full pipe.
    std::mem::forget(rx);
    child
}

fn markers(dir: &Path) -> Vec<String> {
    ["running.json", "running.json.bak"].into_iter().filter(|n| dir.join(n).exists()).map(str::to_string).collect()
}

fn stop_with(signal: &str) {
    let dir = scratch(signal);
    let mut child = start(&dir);
    assert!(!markers(&dir).is_empty(), "a running server leaves its note ({signal})");
    let status = Command::new("kill")
        .args([&format!("-{signal}"), &child.id().to_string()])
        .status()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(30);
    let exit = loop {
        if let Some(s) = child.try_wait().unwrap_or_else(|e| panic!("{e}")) {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the server did not stop after {signal}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(exit.success(), "a stop by {signal} is a clean exit, not a crash: {exit:?}");
    assert_eq!(markers(&dir), Vec::<String>::new(), "the next start must not see a crash after {signal}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ctrl_c_stops_cleanly_and_leaves_no_crash_note() {
    stop_with("INT");
}

#[test]
fn a_service_stop_stops_cleanly_and_leaves_no_crash_note() {
    stop_with("TERM");
}
