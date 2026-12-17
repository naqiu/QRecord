//! Smoke test for `CaptureSession`: start, consume frames for 3 s, stop, and
//! assert the stop is bounded and the newest-frame policy is visible in the
//! counters. Run: `cargo run -p qrecord-capture --bin session-smoke`

use std::time::{Duration, Instant};

use qrecord_capture::session::{CaptureOptions, CaptureSession};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = CaptureOptions {
        cursor: true,
        min_update_interval: Duration::from_millis(50),
        ..Default::default()
    };
    let session = CaptureSession::start(options)?;
    println!(
        "session        : {} ({}x{} @ {} Hz)",
        session.monitor_name, session.width, session.height, session.refresh_hz
    );

    let run_for = Duration::from_secs(3);
    let start = Instant::now();
    let mut consumed = 0u64;
    let mut bytes_ok = true;
    let mut first_frame_at = None;
    while start.elapsed() < run_for {
        if let Some(frame) = session.take_latest() {
            consumed += 1;
            if first_frame_at.is_none() {
                first_frame_at = Some(start.elapsed());
            }
            let expected = frame.width as usize * frame.height as usize * 4;
            if frame.bgra.len() != expected {
                bytes_ok = false;
                eprintln!("bad frame size: {} != {expected}", frame.bgra.len());
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let produced = session.counters().frames();
    let replaced = session.counters().replaced();
    let stop_latency = session.stop();

    println!("produced       : {produced} frames");
    println!("consumed       : {consumed} frames");
    println!("replaced       : {replaced} frames (newest-frame policy)");
    println!(
        "first frame    : {:.1} ms",
        first_frame_at.unwrap_or_default().as_secs_f64() * 1000.0
    );
    println!(
        "stop latency   : {:.1} ms",
        stop_latency.as_secs_f64() * 1000.0
    );
    println!("frame sizes    : {}", if bytes_ok { "ok" } else { "WRONG" });

    assert!(produced > 0, "no frames produced");
    assert!(consumed > 0, "consumer saw no frames");
    assert!(bytes_ok, "frame buffer size mismatch");
    assert!(stop_latency < Duration::from_secs(1), "stop took too long");
    println!("smoke test     : PASS");
    Ok(())
}
