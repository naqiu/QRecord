//! `capture-probe` — M1 measurement for Windows Graphics Capture.
//!
//! Runs a free-threaded WGC session against the primary monitor for N seconds and
//! reports: delivered fps, frame-gap tail, the cost of `Frame::buffer()` (GPU →
//! staging copy + map), and the cost of copying the mapped frame into a
//! contiguous CPU buffer (what a naive pipeline pays per frame).
//!
//! Usage: `capture-probe [seconds]` or `QRECORD_SPIKE_SECS=10 capture-probe`.

use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use qrecord_capture::stats::FrameStats;
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

struct ProbeFlags {
    stats: Arc<Mutex<FrameStats>>,
    duration: Duration,
}

struct Probe {
    stats: Arc<Mutex<FrameStats>>,
    started: Instant,
    duration: Duration,
    scratch: Vec<u8>,
    stopped: bool,
}

impl GraphicsCaptureApiHandler for Probe {
    type Flags = ProbeFlags;
    type Error = Box<dyn Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            stats: ctx.flags.stats,
            started: Instant::now(),
            duration: ctx.flags.duration,
            scratch: Vec::new(),
            stopped: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        // Accessing the raw texture compiles and is valid inside the callback;
        // it is callback-scoped and `!Send`, which is the M1 design constraint.
        let texture_ok = {
            let _texture = frame.as_raw_texture();
            true
        };
        let (width, height, format) = (frame.width(), frame.height(), frame.color_format());

        let t0 = Instant::now();
        let buffer = frame.buffer()?;
        let t1 = Instant::now();
        // Worst-case CPU path: make a contiguous copy of every pixel.
        let copied = buffer.as_nopadding_buffer(&mut self.scratch);
        let t2 = Instant::now();
        // Touch the data so the copy cannot be optimised away.
        let checksum = copied.first().copied().unwrap_or(0) as u64
            ^ copied.last().copied().unwrap_or(0) as u64;
        let bytes = copied.len() as u64;
        drop(buffer);

        {
            let mut s = self.stats.lock().map_err(|_| "stats mutex poisoned")?;
            s.width = width;
            s.height = height;
            s.color_format = format!("{format:?}");
            s.texture_accessible = texture_ok;
            s.record(
                self.started.elapsed().as_nanos() as u64,
                t1.duration_since(t0).as_nanos() as u64,
                t2.duration_since(t1).as_nanos() as u64,
                bytes,
            );
            let _ = checksum;
        }

        if !self.stopped && self.started.elapsed() >= self.duration {
            self.stopped = true;
            capture_control.stop();
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        // Monitor disconnected / session closed by the OS.
        self.stopped = true;
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .or_else(|| {
            std::env::var("QRECORD_SPIKE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(8);
    let duration = Duration::from_secs(secs.clamp(1, 300));

    let monitor = Monitor::primary()?;
    println!(
        "monitor        : {} ({})",
        monitor.name().unwrap_or_default(),
        monitor.device_name().unwrap_or_default()
    );
    println!(
        "resolution     : {}x{} @ {} Hz",
        monitor.width().unwrap_or(0),
        monitor.height().unwrap_or(0),
        monitor.refresh_rate().unwrap_or(0)
    );
    println!("planned run    : {} s", duration.as_secs());
    println!("starting WGC session...");

    let stats = Arc::new(Mutex::new(FrameStats::default()));
    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::WithCursor,
        DrawBorderSettings::WithoutBorder, // IsBorderRequired(false)
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        ProbeFlags {
            stats: stats.clone(),
            duration,
        },
    );

    Probe::start(settings)?;

    let guard = stats.lock().map_err(|_| "stats mutex poisoned")?;
    let summary = guard.summary();
    println!();
    summary.print();
    if let Some(first) = guard.first_arrival_ns {
        println!("  first frame   : {:.1} ms after start", first as f64 / 1e6);
    }
    Ok(())
}
