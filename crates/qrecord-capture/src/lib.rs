//! Windows Graphics Capture for QRecord.
//!
//! M1 spike scope: prove that a free-threaded WGC session can deliver frames at
//! the monitor's refresh rate on the reference laptop, and measure what it costs
//! to get those frames into CPU-visible memory. The M1 decision (copy inside the
//! callback vs. own the WGC session) is made from `capture-probe` numbers.
//!
//! The public capture session will land here once the encoder path exists; the
//! probe binary is deliberately separate so it can be deleted without touching
//! the production path.

pub mod pick;
pub mod session;
pub mod stats;

pub use pick::{MonitorInfo, WindowInfo, list_monitors, list_windows};
pub use session::{CaptureOptions, CaptureSession, CaptureTarget, FrameData};
