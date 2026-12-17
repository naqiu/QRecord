//! System tray icon (raw Win32, no dependencies).
//!
//! A message-only window on its own thread owns a `Shell_NotifyIconW` icon:
//! left click shows the main window, right click opens a menu with
//! "Open QRecord", "Open recordings folder" and "Quit QRecord".

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};

use crate::exclude;

/// Events the tray sends to the UI thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    NewRecording,
    Settings,
}

static EVENT_TX: OnceLock<Sender<TrayEvent>> = OnceLock::new();
static EVENT_RX: Mutex<Option<Receiver<TrayEvent>>> = Mutex::new(None);
static RECORDING: AtomicBool = AtomicBool::new(false);

/// Main view calls this when a recording starts or ends; the tray greys out
/// Quit while a recording is running.
pub fn set_recording(recording: bool) {
    RECORDING.store(recording, Ordering::Release);
}

/// Take the receiver for tray-originated events (once, from the main view).
pub fn take_events() -> Option<Receiver<TrayEvent>> {
    EVENT_RX.lock().ok().and_then(|mut g| g.take())
}

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_COMMAND: u32 = 0x0111;
const WM_NULL: u32 = 0x0000;
const WM_APP: u32 = 0x8000;
const WM_TRAY: u32 = WM_APP + 1;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONUP: u32 = 0x0205;

const NIM_ADD: u32 = 0x0;
const NIM_DELETE: u32 = 0x2;
const NIF_MESSAGE: u32 = 0x1;
const NIF_ICON: u32 = 0x2;
const NIF_TIP: u32 = 0x4;

const MF_STRING: u32 = 0x0;
const MF_GRAYED: u32 = 0x1;
const MF_SEPARATOR: u32 = 0x800;
const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_RETURNCMD: u32 = 0x0100;

const IDI_APPLICATION: usize = 32512;
const SW_RESTORE: i32 = 9;
const SW_SHOW: i32 = 5;

const CMD_SHOW: u32 = 1;
const CMD_OPEN_FOLDER: u32 = 2;
const CMD_QUIT: u32 = 3;
const CMD_NEW: u32 = 4;
const CMD_SETTINGS: u32 = 5;

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    hwnd: *mut c_void,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: *mut c_void,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_timeout_or_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: Guid,
    h_balloon_icon: *mut c_void,
}

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: Option<unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: *mut c_void,
    h_icon: *mut c_void,
    h_cursor: *mut c_void,
    hbr_background: *mut c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt_x: i32,
    pt_y: i32,
    lprivate: u32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: *mut c_void,
        menu: *mut c_void,
        instance: *mut c_void,
        param: *mut c_void,
    ) -> *mut c_void;
    fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn DestroyWindow(hwnd: *mut c_void) -> i32;
    fn LoadIconW(instance: *mut c_void, icon: *const u16) -> *mut c_void;
    fn CreatePopupMenu() -> *mut c_void;
    fn AppendMenuW(menu: *mut c_void, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenu(
        menu: *mut c_void,
        flags: u32,
        x: i32,
        y: i32,
        reserved: i32,
        hwnd: *mut c_void,
        rect: *const c_void,
    ) -> i32;
    fn DestroyMenu(menu: *mut c_void) -> i32;
    fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    fn ShowWindow(hwnd: *mut c_void, cmd: i32) -> i32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *const NotifyIconDataW) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcessId() -> u32;
}

static OUTPUT_DIR: OnceLock<PathBuf> = OnceLock::new();
static ICON_DIR: OnceLock<PathBuf> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main_window() -> *mut c_void {
    exclude::find_window_by_title("QRecord")
}

unsafe fn show_main_window() {
    let hwnd = main_window();
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            ShowWindow(hwnd, SW_SHOW);
        }
        exclude::force_foreground(hwnd);
    }
}

unsafe fn quit() {
    let hwnd = main_window();
    if !hwnd.is_null() {
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: *mut c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    unsafe {
        match msg {
            WM_TRAY => {
                match lparam as u32 {
                    WM_LBUTTONUP => show_main_window(),
                    WM_RBUTTONUP => {
                        let menu = CreatePopupMenu();
                        if menu.is_null() {
                            return 0;
                        }
                        let recording = RECORDING.load(Ordering::Acquire);
                        let show = wide("Open QRecord");
                        let new_rec = wide("New recording");
                        let settings = wide("Settings");
                        let folder = wide("Open recordings folder");
                        let quit_item = if recording {
                            wide("Quit QRecord (recording in progress)")
                        } else {
                            wide("Quit QRecord")
                        };
                        AppendMenuW(menu, MF_STRING, CMD_SHOW as usize, show.as_ptr());
                        AppendMenuW(
                            menu,
                            if recording {
                                MF_STRING | MF_GRAYED
                            } else {
                                MF_STRING
                            },
                            CMD_NEW as usize,
                            new_rec.as_ptr(),
                        );
                        AppendMenuW(
                            menu,
                            if recording {
                                MF_STRING | MF_GRAYED
                            } else {
                                MF_STRING
                            },
                            CMD_SETTINGS as usize,
                            settings.as_ptr(),
                        );
                        AppendMenuW(menu, MF_STRING, CMD_OPEN_FOLDER as usize, folder.as_ptr());
                        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                        AppendMenuW(
                            menu,
                            if recording {
                                MF_STRING | MF_GRAYED
                            } else {
                                MF_STRING
                            },
                            CMD_QUIT as usize,
                            quit_item.as_ptr(),
                        );
                        let (pt_x, pt_y) = exclude::cursor_pos();
                        // Required so the menu closes when clicking elsewhere.
                        SetForegroundWindow(hwnd);
                        let cmd = TrackPopupMenu(
                            menu,
                            TPM_RIGHTBUTTON | TPM_RETURNCMD,
                            pt_x,
                            pt_y,
                            0,
                            hwnd,
                            std::ptr::null(),
                        );
                        PostMessageW(hwnd, WM_NULL, 0, 0);
                        DestroyMenu(menu);
                        match cmd as u32 {
                            CMD_SHOW => show_main_window(),
                            CMD_NEW => {
                                if let Some(tx) = EVENT_TX.get() {
                                    let _ = tx.send(TrayEvent::NewRecording);
                                }
                            }
                            CMD_SETTINGS => {
                                if !recording {
                                    show_main_window();
                                    if let Some(tx) = EVENT_TX.get() {
                                        let _ = tx.send(TrayEvent::Settings);
                                    }
                                }
                            }
                            CMD_OPEN_FOLDER => {
                                if let Some(dir) = OUTPUT_DIR.get() {
                                    let _ = std::fs::create_dir_all(dir);
                                    let _ =
                                        std::process::Command::new("explorer.exe").arg(dir).spawn();
                                }
                            }
                            CMD_QUIT => {
                                if !recording {
                                    quit();
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                0
            }
            WM_COMMAND => {
                match wparam as u32 {
                    CMD_SHOW => show_main_window(),
                    CMD_QUIT => quit(),
                    _ => {}
                }
                0
            }
            WM_DESTROY => 0,
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Start the tray thread. `output_dir` is opened by the context menu; the
/// tray icon is the generated QRecord icon from `icon_dir` (generic fallback).
pub fn spawn(output_dir: PathBuf, icon_dir: PathBuf) {
    let _ = OUTPUT_DIR.set(output_dir);
    let _ = ICON_DIR.set(icon_dir);
    let (tx, rx) = channel();
    let _ = EVENT_TX.set(tx);
    if let Ok(mut slot) = EVENT_RX.lock() {
        *slot = Some(rx);
    }
    let _ = std::thread::Builder::new()
        .name("qrecord.tray".into())
        .spawn(|| unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class_name = wide("QRecordTrayWindow");
            let wc = WndClassW {
                style: 0,
                lpfn_wnd_proc: Some(wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: instance,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: std::ptr::null_mut(),
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
            };
            if RegisterClassW(&wc) == 0 {
                tracing::warn!(
                    "tray: RegisterClassW failed (pid {})",
                    GetCurrentProcessId()
                );
                return;
            }
            // HWND_MESSAGE = -3: message-only window, never shown.
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                (-3isize) as *mut c_void,
                std::ptr::null_mut(),
                instance,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                tracing::warn!("tray: CreateWindowExW failed");
                return;
            }
            // Our own icon resource (ID 1, embedded by build.rs); fall back to the
            // stock application icon if the resource is somehow missing.
            // Prefer the generated QRecord .ico (accent square + white dot); fall
            // back to the embedded resource, then to the stock app icon.
            let mut icon = match ICON_DIR.get() {
                Some(dir) => crate::icon::load_icon(dir),
                None => std::ptr::null_mut(),
            };
            if icon.is_null() {
                icon = LoadIconW(GetModuleHandleW(std::ptr::null()), 1 as *const u16);
            }
            if icon.is_null() {
                icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as *const u16);
            }
            let mut data: NotifyIconDataW = std::mem::zeroed();
            data.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
            data.hwnd = hwnd;
            data.u_id = 1;
            data.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            data.u_callback_message = WM_TRAY;
            data.h_icon = icon;
            let tip = wide("QRecord — press Win+Shift+Q to record a region");
            for (dst, src) in data.sz_tip.iter_mut().zip(tip.iter()) {
                *dst = *src;
            }
            let added = Shell_NotifyIconW(NIM_ADD, &data) != 0;
            tracing::info!("tray icon added: {added}");
            if !added {
                DestroyWindow(hwnd);
                return;
            }
            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            Shell_NotifyIconW(NIM_DELETE, &data);
        });
}
