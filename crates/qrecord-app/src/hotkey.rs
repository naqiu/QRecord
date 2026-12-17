//! Global hotkey: Win+Shift+R toggles region selection / stop recording.
//!
//! `RegisterHotKey` with a null window posts `WM_HOTKEY` to the calling
//! thread's message queue, so a dedicated thread runs a plain `GetMessageW`
//! loop and forwards presses through a channel. No window or subclassing.

use std::ffi::c_void;
use std::sync::mpsc::{Receiver, channel};

const MOD_SHIFT: u32 = 0x0004;
const MOD_WIN: u32 = 0x0008;
const MOD_NOREPEAT: u32 = 0x4000;
/// Win+Shift+Q ("Q" for QRecord). Win+Shift+R is taken by Snipping Tool's
/// screen recording on current Windows 11 builds, so it cannot be registered.
const VK_Q: u32 = 0x51;
const WM_HOTKEY: u32 = 0x0312;
const HOTKEY_ID: i32 = 1;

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
    fn RegisterHotKey(hwnd: *mut c_void, id: i32, modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: *mut c_void, id: i32) -> i32;
    fn GetMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// First message from the thread: whether Win+Shift+R was claimed.
    Registered(bool),
    Pressed,
}

/// Starts the hotkey thread. Returns the receiver the UI polls.
pub fn spawn_hotkey_listener() -> Receiver<HotkeyEvent> {
    let (tx, rx) = channel();
    let spawned = std::thread::Builder::new()
        .name("qrecord.hotkey".into())
        .spawn(move || unsafe {
            let ok = RegisterHotKey(
                std::ptr::null_mut(),
                HOTKEY_ID,
                MOD_WIN | MOD_SHIFT | MOD_NOREPEAT,
                VK_Q,
            ) != 0;
            if !ok {
                // 1409 = ERROR_HOTKEY_ALREADY_REGISTERED
                tracing::warn!(
                    "RegisterHotKey(Win+Shift+Q) failed, GetLastError={}",
                    GetLastError()
                );
            }
            let _ = tx.send(HotkeyEvent::Registered(ok));
            if !ok {
                return;
            }
            let mut msg: Msg = std::mem::zeroed();
            loop {
                let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if r <= 0 {
                    break;
                }
                if msg.message == WM_HOTKEY && msg.wparam == HOTKEY_ID as usize {
                    if tx.send(HotkeyEvent::Pressed).is_err() {
                        break; // UI gone
                    }
                }
            }
            UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
        });
    if spawned.is_err() {
        let (tx2, _) = channel();
        let _ = tx2.send(HotkeyEvent::Registered(false));
    }
    rx
}
