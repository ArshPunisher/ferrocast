//! Grabs a few pictures of a Wayland screen through the desktop portal and says whether they
//! are black and whether they change. Run it only in a test session, never on a real desktop:
//! `cargo run -p ferrocore --example wayland_capture -- [seconds]`.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use ferrocore::screen::{ScreenCapture, Target};
    use std::time::{Duration, Instant};

    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(15);
    let cap = ScreenCapture::start_with(Target::Display(0), 640, 360, 15, true, false, &[])?;
    let end = Instant::now() + Duration::from_secs(secs);
    let mut means: Vec<f64> = Vec::new();
    while Instant::now() < end {
        if let Some(why) = cap.ended() {
            return Err(format!("ended: {why}").into());
        }
        if let Some(p) = cap.take() {
            let sum: u64 =
                p.rgba.as_chunks::<4>().0.iter().map(|px| u64::from(px[0]) + u64::from(px[1]) + u64::from(px[2])).sum();
            let mean = sum as f64 / (p.rgba.len() / 4) as f64 / 3.0;
            println!("frame {}x{} mean {mean:.2}", p.width, p.height);
            means.push(mean);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let lo = means.iter().copied().fold(f64::MAX, f64::min);
    let hi = means.iter().copied().fold(f64::MIN, f64::max);
    println!("frames {} min {lo:.2} max {hi:.2}", means.len());
    if means.len() < 3 || hi < 20.0 || (hi - lo) < 0.05 {
        return Err("black, still, or too few pictures".into());
    }
    println!("OK: the picture isn't black and it moves");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
