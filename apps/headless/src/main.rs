//! `ferrocast-headless`: the engine and local server with no window, for a spare PC or a
//! Linux server. Open the printed link in a browser to use the dashboard.

// The engine is big enough that, in a debug build, Apple's linker cannot encode the unwind
// offsets of the whole program in its compact table and says so on every link ("__eh_frame
// section too large"). It then reads the DWARF tables for those frames; panics still unwind
// (checked: a panic inside `catch_unwind` returns `Err`). Only debug builds are muted, so the
// same message from a release link is still shown. Do not "fix" it with
// `-Wl,-no_compact_unwind`: that drops `__unwind_info` and a panic then aborts the process.
#![cfg_attr(debug_assertions, allow(linker_messages))]

use std::path::PathBuf;

fn usage() -> &'static str {
    "ferrocast-headless [--data <dir>] [--port <port>] [--lan]\n\
     \n\
     --data  where Ferrocast keeps its data (default: the user's data folder)\n\
     --port  first port to try (default 47820)\n\
     --lan   accept connections from other devices on the network (a session is still required)"
}

#[tokio::main]
async fn main() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    let mut dir: Option<PathBuf> = None;
    let mut opts = ferrocast_server::ServeOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--data" => dir = args.next().map(PathBuf::from),
            "--port" => match args.next().and_then(|p| p.parse().ok()) {
                Some(p) => opts.port = p,
                None => fail("--port needs a number"),
            },
            "--lan" => opts.lan = true,
            "--export-specs" => {
                let Some(out_dir) = args.next().map(PathBuf::from) else {
                    fail("--export-specs needs a directory path");
                };
                if let Err(e) = export_specs(&out_dir) {
                    fail(&format!("couldn't write specs: {e}"));
                }
                return;
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return;
            }
            other => fail(&format!("unknown option {other}")),
        }
    }
    let dir = dir
        .or_else(|| std::env::var_os("FERROCAST_HOME").map(PathBuf::from))
        .unwrap_or_else(|| dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("Ferrocast"));

    let engine = match ferrocast_engine::Engine::start(&dir).await {
        Ok(e) => e,
        Err(e) => fail(&format!("couldn't start: {e}")),
    };
    // No window and no Studio here: the dashboard is told, so it never asks for the Studio's stats.
    engine.set_headless();
    let lan = opts.lan;
    let server = match ferrocast_server::serve(engine.clone(), opts).await {
        Ok(s) => s,
        Err(e) => fail(&format!("the local server couldn't start: {e}")),
    };
    let code = server.sessions.new_code();
    println!("Ferrocast is running at {}", server.base_url());
    println!("Data folder: {}", dir.display());
    println!("Open the dashboard (this link works once, for 2 minutes):");
    println!("  {}/app/#pair={code}", server.base_url());
    if lan {
        println!("From another device on this network, use this computer's address instead of 127.0.0.1:");
        println!("  http://<this-computer's-ip>:{}/app/#pair={code}", server.addr.port());
    }
    if let Some(signal) = stop_signal().await {
        println!("Stopping ({signal}).");
    }
    // A stop that was asked for is a clean one: data flushed, and the "running" notes removed, so
    // the next start is not taken for a crash and answered with Safe Mode.
    engine.shutdown();
    engine.clear_running_marker();
}

/// Waits until the process is asked to stop: Ctrl+C (SIGINT) anywhere, and on Unix SIGTERM too,
/// which is what a service manager (systemd, Docker, launchd) sends. `None` when signals can't
/// be listened for at all (then the server just runs until it is killed).
async fn stop_signal() -> Option<&'static str> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok()?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => r.ok().map(|()| "Ctrl+C"),
            _ = term.recv() => Some("SIGTERM"),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.ok().map(|()| "Ctrl+C")
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("ferrocast-headless: {msg}\n\n{}", usage());
    std::process::exit(2);
}

fn export_specs(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let oa = ferrocast_server::spec::openapi_pretty().map_err(std::io::Error::other)?;
    std::fs::write(dir.join("openapi.json"), oa)?;
    let aa = ferrocast_server::spec::asyncapi_pretty().map_err(std::io::Error::other)?;
    std::fs::write(dir.join("asyncapi.json"), aa)?;
    Ok(())
}
