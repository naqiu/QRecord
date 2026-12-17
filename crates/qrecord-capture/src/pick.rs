//! Enumerating capture targets for the UI pickers: active monitors and
//! top-level windows that can be captured with Windows Graphics Capture.

use windows_capture::monitor::Monitor;
use windows_capture::window::Window;

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    /// One-based monitor index for `CaptureTarget::Monitor`.
    pub index: usize,
    pub name: String,
    pub device: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub primary: bool,
}

/// All active displays, primary first.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let primary_index = Monitor::primary().ok().and_then(|m| m.index().ok());
    let mut out = Vec::new();
    if let Ok(list) = Monitor::enumerate() {
        for m in list {
            let index = m.index().unwrap_or(0);
            let name = m
                .name()
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Display {index}"));
            out.push(MonitorInfo {
                index,
                name,
                device: m.device_name().unwrap_or_default(),
                width: m.width().unwrap_or(0),
                height: m.height().unwrap_or(0),
                refresh_hz: m.refresh_rate().unwrap_or(0),
                primary: Some(index) == primary_index,
            });
        }
    }
    out.sort_by_key(|m| (!m.primary, m.index));
    out
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    /// Raw HWND as an integer; pass to `CaptureTarget::Window`.
    pub hwnd: isize,
    pub title: String,
    pub process: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Visible, capturable top-level windows of other processes, in Z order.
pub fn list_windows() -> Vec<WindowInfo> {
    let own_pid = std::process::id();
    let mut out = Vec::new();
    if let Ok(list) = Window::enumerate() {
        for w in list {
            let Ok(title) = w.title() else { continue };
            if title.trim().is_empty() {
                continue;
            }
            if w.process_id().ok() == Some(own_pid) {
                continue;
            }
            let process = w.process_name().unwrap_or_default();
            if process.to_ascii_lowercase().contains("qrecord") {
                continue;
            }
            let Ok(rect) = w.rect() else { continue };
            let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
            if width < 32 || height < 32 {
                continue;
            }
            out.push(WindowInfo {
                hwnd: w.as_raw_hwnd() as isize,
                title,
                process,
                x: rect.left,
                y: rect.top,
                width,
                height,
            });
        }
    }
    out
}
