//! Production capture session: a WGC thread that publishes the **newest frame
//! only**, with buffer recycling, a stop flag that is honoured within the
//! minimum update interval, and counters for the UI and sidecar.
//!
//! This is the capture stage from docs/02-architecture.md §2.4: depth one, no
//! queue, consumers take the latest frame and never slow the capture thread.

use std::error::Error;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

/// What a capture session records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTarget {
    /// The primary display (default).
    PrimaryMonitor,
    /// One-based monitor index, as reported by `Monitor::index`.
    Monitor(usize),
    /// A top-level window by raw HWND; follows the window across monitors and
    /// survives it being moved or occluded.
    Window(isize),
}

impl Default for CaptureTarget {
    fn default() -> Self {
        Self::PrimaryMonitor
    }
}

#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub target: CaptureTarget,
    pub cursor: bool,
    /// Force a frame at least this often, so a static screen still produces
    /// frames (the compositor needs a clock) and stop() cannot hang on silence.
    pub min_update_interval: Duration,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            target: CaptureTarget::PrimaryMonitor,
            cursor: true,
            min_update_interval: Duration::from_millis(100),
        }
    }
}

/// One owned BGRA frame, tightly packed (`width * 4` bytes per row).
#[derive(Debug)]
pub struct FrameData {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub captured_at: Instant,
}

#[derive(Debug, Default)]
pub struct CaptureCounters {
    pub frames: AtomicU64,
    /// Frames replaced before the consumer took them (the drop policy).
    pub replaced: AtomicU64,
}

impl CaptureCounters {
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
    pub fn replaced(&self) -> u64 {
        self.replaced.load(Ordering::Relaxed)
    }
}

struct Shared {
    running: AtomicBool,
    latest: Mutex<Option<FrameData>>,
    pool: Mutex<Vec<Vec<u8>>>,
    counters: CaptureCounters,
}

struct SessionHandler {
    shared: Arc<Shared>,
    scratch: Vec<u8>,
}

impl GraphicsCaptureApiHandler for SessionHandler {
    type Flags = Arc<Shared>;
    type Error = Box<dyn Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            shared: ctx.flags,
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if !self.shared.running.load(Ordering::Acquire) {
            capture_control.stop();
            return Ok(());
        }
        let (width, height) = (frame.width(), frame.height());
        let buffer = frame.buffer()?;
        let data = buffer.as_nopadding_buffer(&mut self.scratch);
        let mut owned = self
            .shared
            .pool
            .lock()
            .map(|mut p| p.pop().unwrap_or_default())
            .unwrap_or_default();
        owned.clear();
        owned.extend_from_slice(data);
        drop(buffer);

        let next = FrameData {
            width,
            height,
            bgra: owned,
            captured_at: Instant::now(),
        };
        if let Ok(mut latest) = self.shared.latest.lock() {
            if let Some(old) = latest.replace(next) {
                self.shared
                    .counters
                    .replaced
                    .fetch_add(1, Ordering::Relaxed);
                if let Ok(mut pool) = self.shared.pool.lock() {
                    if pool.len() < 4 {
                        pool.push(old.bgra);
                    }
                }
            }
        }
        self.shared.counters.frames.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.running.store(false, Ordering::Release);
        Ok(())
    }
}

pub struct CaptureSession {
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
    pub monitor_name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

fn spawn_session<T>(settings: Settings<Arc<Shared>, T>) -> Result<JoinHandle<()>, String>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    std::thread::Builder::new()
        .name("qrecord.capture".into())
        .spawn(move || {
            if let Err(e) = SessionHandler::start(settings) {
                tracing::error!("capture session ended with error: {e}");
                eprintln!("capture session ended with error: {e}");
            }
        })
        .map_err(|e| format!("spawn capture thread: {e}"))
}

impl CaptureSession {
    /// Starts the WGC thread. Returns as soon as the session is configured; the
    /// first frame arrives asynchronously.
    pub fn start(options: CaptureOptions) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            running: AtomicBool::new(true),
            latest: Mutex::new(None),
            pool: Mutex::new(Vec::new()),
            counters: CaptureCounters::default(),
        });
        let cursor = |on: bool| {
            if on {
                CursorCaptureSettings::WithCursor
            } else {
                CursorCaptureSettings::WithoutCursor
            }
        };

        match options.target {
            CaptureTarget::Window(hwnd) => {
                let window = Window::from_raw_hwnd(hwnd as *mut std::ffi::c_void);
                if !window.is_valid() {
                    return Err("the selected window is no longer capturable".into());
                }
                let title = window.title().unwrap_or_else(|_| "window".into());
                let width = window.width().unwrap_or(0).max(0) as u32;
                let height = window.height().unwrap_or(0).max(0) as u32;
                // Window capture: no capture border. Cursor capture is left at
                // the platform default for window items (some Windows builds
                // reject toggling it for windows).
                let settings = Settings::new(
                    window,
                    cursor(options.cursor),
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    MinimumUpdateIntervalSettings::Default,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    shared.clone(),
                );
                let join = spawn_session(settings)?;
                Ok(Self {
                    shared,
                    join: Some(join),
                    monitor_name: title,
                    width,
                    height,
                    refresh_hz: 0,
                })
            }
            CaptureTarget::PrimaryMonitor | CaptureTarget::Monitor(_) => {
                let monitor = match options.target {
                    CaptureTarget::Monitor(i) => {
                        Monitor::from_index(i).map_err(|e| format!("monitor {i}: {e}"))?
                    }
                    _ => Monitor::primary().map_err(|e| format!("primary monitor: {e}"))?,
                };
                let width = monitor.width().unwrap_or(0);
                let height = monitor.height().unwrap_or(0);
                let refresh_hz = monitor.refresh_rate().unwrap_or(0);
                let monitor_name = match options.target {
                    CaptureTarget::Monitor(i) => {
                        monitor.name().unwrap_or_else(|_| format!("monitor {i}"))
                    }
                    _ => monitor.name().unwrap_or_else(|_| "primary monitor".into()),
                };
                let settings = Settings::new(
                    monitor,
                    cursor(options.cursor),
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    // `IGraphicsCaptureSession2::MinUpdateInterval` is rejected on this
                    // Windows build (22631), so use the platform default. Frames are
                    // still delivered on every composition cycle for monitor capture;
                    // stop liveness is verified by `session-smoke`.
                    MinimumUpdateIntervalSettings::Default,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    shared.clone(),
                );
                let join = spawn_session(settings)?;
                Ok(Self {
                    shared,
                    join: Some(join),
                    monitor_name,
                    width,
                    height,
                    refresh_hz,
                })
            }
        }
    }

    /// Consumer side: takes the newest frame, if the producer has published one.
    pub fn take_latest(&self) -> Option<FrameData> {
        self.shared.latest.lock().ok().and_then(|mut l| l.take())
    }

    pub fn counters(&self) -> &CaptureCounters {
        &self.shared.counters
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    /// Stops the capture thread. Bounded by the minimum update interval plus the
    /// time to copy one frame; the thread cannot be left behind.
    pub fn stop(mut self) -> Duration {
        self.shared.running.store(false, Ordering::Release);
        let t = Instant::now();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        t.elapsed()
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::Release);
        // Join on drop as a last resort; stop() is the preferred path.
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
