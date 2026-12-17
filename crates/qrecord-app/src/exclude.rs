//! Keeps QRecord's own windows out of every capture (WGC, OBS, Teams, ...) by
//! setting `WDA_EXCLUDEFROMCAPTURE` on the app's top-level window.
//!
//! GPUI does not expose the native HWND, so this finds the visible top-level
//! windows owned by this process with `EnumWindows`. It keeps polling until the
//! affinity is set *and* reads back, because the window may exist before it is
//! composited, in which case the first attempt is refused.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(
        cb: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>,
        lparam: *mut c_void,
    ) -> i32;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: *mut c_void) -> i32;
    fn SetWindowDisplayAffinity(hwnd: *mut c_void, affinity: u32) -> i32;
    fn GetWindowDisplayAffinity(hwnd: *mut c_void, affinity: *mut u32) -> i32;
    fn GetWindowTextW(hwnd: *mut c_void, buf: *mut u16, max: i32) -> i32;
    fn SetWindowPos(
        hwnd: *mut c_void,
        after: *mut c_void,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn GetWindowLongPtrW(hwnd: *mut c_void, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: *mut c_void, index: i32, value: isize) -> isize;
    fn AdjustWindowRectExForDpi(
        rect: *mut Rect,
        style: u32,
        menu: i32,
        ex_style: u32,
        dpi: u32,
    ) -> i32;
    fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
    fn GetDpiForWindow(hwnd: *mut c_void) -> u32;
    fn GetCursorPos(pt: *mut Point) -> i32;
    fn SetCursorPos(x: i32, y: i32) -> i32;
    fn ScreenToClient(hwnd: *mut c_void, pt: *mut Rect) -> i32;
    fn GetForegroundWindow() -> *mut c_void;
    fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: i32) -> i32;
    fn BringWindowToTop(hwnd: *mut c_void) -> i32;
    fn SetFocus(hwnd: *mut c_void) -> *mut c_void;
    fn SwitchToThisWindow(hwnd: *mut c_void, alt_tab: i32);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
}

/// Force `hwnd` to the foreground even when another process owns the
/// foreground window, using the AttachThreadInput trick. A freshly opened
/// overlay only receives focus (and GPUI only presents its first frame) once it
/// is the active window; plain `SetForegroundWindow` is refused by Windows for
/// background processes.
pub fn force_foreground(hwnd: *mut c_void) {
    unsafe {
        let fg = GetForegroundWindow();
        let mut fg_pid = 0u32;
        let fg_tid = if fg.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, &mut fg_pid)
        };
        let cur = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != cur && AttachThreadInput(cur, fg_tid, 1) != 0;
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        SwitchToThisWindow(hwnd, 1);
        if attached {
            AttachThreadInput(cur, fg_tid, 0);
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn ReleaseCapture() -> i32;
}

/// Start moving the window with the native Windows move loop. GPUI 0.3's
/// `Window::start_window_move` is a no-op on Windows, and calling the modal
/// `WM_NCLBUTTONDOWN` directly inside a GPUI mouse handler re-enters GPUI's
/// input dispatch. Release the mouse capture on the UI thread and let a
/// short-lived helper thread send `WM_NCLBUTTONDOWN(HTCAPTION)` once the
/// click handler has returned; the UI thread then runs the native move loop.
pub fn begin_window_drag_by_title(title: &str) -> bool {
    let hwnd = find_window_by_title(title) as usize;
    if hwnd == 0 {
        return false;
    }
    unsafe {
        ReleaseCapture();
    }
    std::thread::Builder::new()
        .name("qrecord.drag".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            unsafe {
                // WM_NCLBUTTONDOWN = 0x00A1, HTCAPTION = 2
                SendMessageW(hwnd as *mut c_void, 0x00A1, 2, 0);
            }
        })
        .is_ok()
}

/// Make GPUI present the first frame of a freshly created transparent overlay.
/// A synthetic click is posted straight to the overlay's own message queue (never
/// to whatever is physically under the cursor): it hits our zero-size "click"
/// handler, which clears the selection, and the resulting redraw presents the
/// scrim and hint bar. Without it the overlay stays unpainted until the user's
/// first real mouse press. Returns true if the window was found.
pub fn post_present_probe_by_title(title: &str) -> bool {
    let title_wide: Vec<u16> = title.encode_utf16().collect();
    let mut s = TitleSearch {
        pid: unsafe { GetCurrentProcessId() },
        title: title_wide,
        found: std::ptr::null_mut(),
    };
    unsafe { EnumWindows(Some(title_cb), &mut s as *mut _ as *mut c_void) };
    if s.found.is_null() {
        return false;
    }
    // Click exactly at the physical cursor, converted to the overlay's client
    // coordinates: down and up at the same point is a zero-size "click", which
    // the overlay clears, so nothing is selected and any real mouse movement
    // that arrives between the posted messages cannot stretch a selection.
    let mut pt = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let (mut cx_pt, mut cy_pt) = (200i32, 200i32);
    unsafe {
        let mut cursor = Point { x: 0, y: 0 };
        if GetCursorPos(&mut cursor) != 0 {
            pt.left = cursor.x;
            pt.top = cursor.y;
            if ScreenToClient(s.found, &mut pt) != 0 {
                cx_pt = pt.left;
                cy_pt = pt.top;
            }
        }
        let lp = (((cy_pt & 0xFFFF) << 16) | (cx_pt & 0xFFFF)) as isize;
        PostMessageW(s.found, 0x0200, 0, lp); // WM_MOUSEMOVE
        std::thread::sleep(Duration::from_millis(15));
        PostMessageW(s.found, 0x0201, 1, lp); // WM_LBUTTONDOWN (MK_LBUTTON)
        std::thread::sleep(Duration::from_millis(25));
        PostMessageW(s.found, 0x0202, 0, lp); // WM_LBUTTONUP
    }
    true
}

/// Move the cursor by one pixel and back. A real mouse-move input makes GPUI
/// present the first frame of a freshly shown transparent overlay window; without
/// it the scrim can stay invisible until the user's first click.
pub fn nudge_cursor() {
    let (x, y) = cursor_pos();
    unsafe {
        SetCursorPos(x + 1, y);
        std::thread::sleep(Duration::from_millis(40));
        SetCursorPos(x, y);
    }
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: *mut c_void,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> *mut c_void;
}

/// Open a file with its default handler (e.g. the default video player).
pub fn open_with_default_app(path: &Path) -> bool {
    let file: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    result as isize > 32
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: *mut c_void,
        attribute: u32,
        value: *const c_void,
        size: u32,
    ) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RedrawWindow(
        hwnd: *mut c_void,
        update: *const c_void,
        region: *const c_void,
        flags: u32,
    ) -> i32;
}

/// Force the native title bar of one of our windows to the app's light/dark
/// theme. `bg`, `text` and `border` are 0x00RRGGBB values.
///
/// * 20 = `DWMWA_USE_IMMERSIVE_DARK_MODE` (19 on older Windows 10)
/// * 34 = border colour, 35 = caption colour, 36 = text colour
///
/// Changing only the dark-mode flag at runtime can leave DWM's caption buttons
/// (and sometimes the small icon) in the previous colour, so the caption and
/// text colours are set explicitly and the non-client frame is redrawn.
pub fn set_titlebar_theme_by_title(
    title: &str,
    dark: bool,
    bg: u32,
    text: u32,
    border: u32,
    timeout_ms: u64,
) -> bool {
    let start = Instant::now();
    let title_wide: Vec<u16> = title.encode_utf16().collect();
    loop {
        let mut s = TitleSearch {
            pid: unsafe { GetCurrentProcessId() },
            title: title_wide.clone(),
            found: std::ptr::null_mut(),
        };
        unsafe { EnumWindows(Some(title_cb), &mut s as *mut _ as *mut c_void) };
        if !s.found.is_null() {
            let hwnd = s.found;
            let value: i32 = i32::from(dark);
            let set_i32 = |attr: u32, v: i32| unsafe {
                DwmSetWindowAttribute(
                    hwnd,
                    attr,
                    &v as *const i32 as *const c_void,
                    std::mem::size_of::<i32>() as u32,
                )
            };
            let to_colorref = |rgb: u32| -> i32 {
                (((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF)) as i32
            };
            let mut ok = set_i32(20, value) == 0;
            if !ok {
                ok = set_i32(19, value) == 0;
            }
            let _ = set_i32(34, to_colorref(border));
            let _ = set_i32(35, to_colorref(bg));
            let _ = set_i32(36, to_colorref(text));
            unsafe {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                // RDW_INVALIDATE | RDW_FRAME | RDW_UPDATENOW
                RedrawWindow(
                    hwnd,
                    std::ptr::null(),
                    std::ptr::null(),
                    0x0001 | 0x0400 | 0x0100,
                );
            }
            return ok;
        }
        if start.elapsed().as_millis() as u64 >= timeout_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Current cursor position in physical screen pixels.
pub fn cursor_pos() -> (i32, i32) {
    let mut pt = Point { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut pt) != 0 {
            (pt.x, pt.y)
        } else {
            (0, 0)
        }
    }
}

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

const HWND_TOPMOST: *mut c_void = -1isize as *mut c_void;
const HWND_NOTOPMOST: *mut c_void = -2isize as *mut c_void;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_FRAMECHANGED: u32 = 0x0020;
const SWP_SHOWWINDOW: u32 = 0x0040;

const GWL_STYLE: i32 = -16;
const GWL_EXSTYLE: i32 = -20;
const WS_CAPTION: isize = 0x00C0_0000;
const WS_THICKFRAME: isize = 0x0004_0000;
const WS_MINIMIZEBOX: isize = 0x0002_0000;
const WS_MAXIMIZEBOX: isize = 0x0001_0000;

/// Switch the main window between normal chrome (native caption with
/// minimise/maximise/close) and the borderless compact recording bar, while
/// resizing the **client** area to `w_logical × h_logical`. Uses
/// `AdjustWindowRectExForDpi` so caption and frame thickness are accounted for
/// at the current DPI.
pub fn configure_window_by_title(
    title: &str,
    w_logical: f32,
    h_logical: f32,
    compact: bool,
    topmost: bool,
    timeout_ms: u64,
) -> bool {
    let start = Instant::now();
    let title_wide: Vec<u16> = title.encode_utf16().collect();
    loop {
        let mut s = TitleSearch {
            pid: unsafe { GetCurrentProcessId() },
            title: title_wide.clone(),
            found: std::ptr::null_mut(),
        };
        unsafe { EnumWindows(Some(title_cb), &mut s as *mut _ as *mut c_void) };
        if !s.found.is_null() {
            let hwnd = s.found;
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
            let scale = dpi as f32 / 96.0;
            let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
            let mut new_style = style;
            let chrome = WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
            if compact {
                new_style &= !chrome;
            } else {
                new_style |= chrome;
            }
            if new_style != style {
                unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, new_style) };
            }
            let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            let mut rc = Rect {
                left: 0,
                top: 0,
                right: (w_logical * scale).round() as i32,
                bottom: (h_logical * scale).round() as i32,
            };
            let adjusted = unsafe {
                AdjustWindowRectExForDpi(&mut rc, new_style as u32, 0, ex_style as u32, dpi as u32)
            } != 0;
            let (mut w, mut h) = (rc.right - rc.left, rc.bottom - rc.top);
            if !adjusted {
                // Fallback for the unlikely failure: assume the old frame size.
                w = ((w_logical + 14.0) * scale).round() as i32;
                h = ((h_logical + 7.0) * scale).round() as i32;
            }
            let mut cur = Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe { GetWindowRect(hwnd, &mut cur) };
            let x = cur.left + ((cur.right - cur.left) - w) / 2;
            let y = cur.top;
            let after = if topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let flags =
                SWP_FRAMECHANGED | SWP_SHOWWINDOW | if topmost { 0 } else { SWP_NOACTIVATE };
            let ok = unsafe { SetWindowPos(hwnd, after, x, y, w, h, flags) } != 0;
            if !topmost {
                force_foreground(hwnd);
            }
            return ok;
        }
        if start.elapsed().as_millis() as u64 >= timeout_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct TitleSearch {
    pid: u32,
    title: Vec<u16>,
    found: *mut c_void,
}

unsafe extern "system" fn title_cb(hwnd: *mut c_void, lparam: *mut c_void) -> i32 {
    unsafe {
        let s = &mut *(lparam as *mut TitleSearch);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != s.pid || IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), 256);
        if n > 0 && &buf[..n as usize] == s.title.as_slice() {
            s.found = hwnd;
            return 0;
        }
        1
    }
}

/// Find one of this process's visible top-level windows by exact title.
pub fn find_window_by_title(title: &str) -> *mut c_void {
    let title_wide: Vec<u16> = title.encode_utf16().collect();
    let mut s = TitleSearch {
        pid: unsafe { GetCurrentProcessId() },
        title: title_wide,
        found: std::ptr::null_mut(),
    };
    unsafe { EnumWindows(Some(title_cb), &mut s as *mut _ as *mut c_void) };
    s.found
}

/// Pin one of this process's windows (matched by exact title) on top of all
/// normal windows, or release it again. Polls briefly because GPUI creates
/// windows asynchronously. Used for the region overlay and the recording bar.
pub fn set_topmost_by_title(title: &str, topmost: bool, timeout_ms: u64) -> bool {
    let start = Instant::now();
    let title_wide: Vec<u16> = title.encode_utf16().collect();
    loop {
        let mut s = TitleSearch {
            pid: unsafe { GetCurrentProcessId() },
            title: title_wide.clone(),
            found: std::ptr::null_mut(),
        };
        unsafe { EnumWindows(Some(title_cb), &mut s as *mut _ as *mut c_void) };
        if !s.found.is_null() {
            let after = if topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let mut flags = SWP_NOMOVE | SWP_NOSIZE;
            if !topmost {
                flags |= SWP_NOACTIVATE;
            }
            let ok = unsafe { SetWindowPos(s.found, after, 0, 0, 0, 0, flags) } != 0;
            // Bring the window forward in both directions: an active overlay
            // presents its first frame immediately, and the normal window comes
            // back in front of the Saved state after the compact bar closes.
            force_foreground(s.found);
            return ok;
        }
        if start.elapsed().as_millis() as u64 >= timeout_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcessId() -> u32;
    fn CreateMutexW(attrs: *mut c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
    fn GetLastError() -> u32;
}

static SINGLE_INSTANCE_MUTEX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// Named-mutex single-instance guard. Returns false when another QRecord already
/// owns the mutex (the caller should just surface the existing window and exit;
/// two instances would fight over the global hotkey and tray icon).
pub fn claim_single_instance() -> bool {
    // Dev/test hook: a suffix allows a second isolated instance for UI tests.
    let suffix = std::env::var("QRECORD_INSTANCE_SUFFIX").unwrap_or_default();
    let name: Vec<u16> = format!("Local\\QRecord.SingleInstance{suffix}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
    if handle.is_null() {
        return true; // cannot create: do not block startup
    }
    let already = unsafe { GetLastError() } == 183; // ERROR_ALREADY_EXISTS
    let _ = SINGLE_INSTANCE_MUTEX.set(handle as usize);
    !already
}

struct Search {
    pid: u32,
    found: Vec<*mut c_void>,
}

unsafe extern "system" fn enum_cb(hwnd: *mut c_void, lparam: *mut c_void) -> i32 {
    unsafe {
        let s = &mut *(lparam as *mut Search);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        // The GPUI main window is the only visible top-level window this process owns.
        if pid == s.pid && IsWindowVisible(hwnd) != 0 {
            s.found.push(hwnd);
        }
        1
    }
}

/// Block until the main window accepts `WDA_EXCLUDEFROMCAPTURE` (or `timeout_ms`
/// elapses), verifying each attempt by reading the affinity back.
pub fn wait_and_exclude(timeout_ms: u64) -> bool {
    let start = Instant::now();
    let mut last = String::from("no visible top-level window for this process yet");
    loop {
        let mut s = Search {
            pid: unsafe { GetCurrentProcessId() },
            found: Vec::new(),
        };
        unsafe { EnumWindows(Some(enum_cb), &mut s as *mut _ as *mut c_void) };
        for hwnd in &s.found {
            let set_ok = unsafe { SetWindowDisplayAffinity(*hwnd, WDA_EXCLUDEFROMCAPTURE) } != 0;
            let mut affinity = 0u32;
            let read_ok = unsafe { GetWindowDisplayAffinity(*hwnd, &mut affinity) } != 0;
            if set_ok && read_ok && affinity == WDA_EXCLUDEFROMCAPTURE {
                return true;
            }
            last = format!(
                "SetWindowDisplayAffinity ok={set_ok} read_ok={read_ok} affinity=0x{affinity:X}"
            );
        }
        if start.elapsed().as_millis() as u64 >= timeout_ms {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Only visible on the debug console; the caller logs the returned false.
    eprintln!("QRecord: self-capture exclusion failed: {last}");
    false
}
