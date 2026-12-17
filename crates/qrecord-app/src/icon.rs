//! QRecord application icon (window, taskbar and tray).
//!
//! The exe carries no Win32 icon resource yet, so Windows falls back to the
//! generic executable icon. This module generates a small multi-use `.ico`
//! (32×32, 32 bpp: accent-blue rounded square with the white QRecord dot) in
//! the app data folder and loads it as an `HICON` for `WM_SETICON` and the tray.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const ICON_SIZE: usize = 32;
const WM_SETICON: u32 = 0x0080;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const IMAGE_ICON: u32 = 1;
const LR_LOADFROMFILE: u32 = 0x0010;

#[link(name = "user32")]
unsafe extern "system" {
    fn LoadImageW(
        instance: *mut c_void,
        name: *const u16,
        typ: u32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> *mut c_void;
    fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
}

fn wide(s: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Build the 32×32 BGRA bitmap (bottom-up rows) and its empty AND mask.
fn render_pixels() -> Vec<u8> {
    let n = ICON_SIZE as i32;
    let radius = 7.0f32;
    let dot_radius = 4.2f32;
    let mut pixels = vec![0u8; ICON_SIZE * ICON_SIZE * 4];
    for row in 0..ICON_SIZE {
        // ICO/DIB stores bottom-up.
        let y = (ICON_SIZE - 1 - row) as f32 + 0.5;
        for x in 0..ICON_SIZE {
            let fx = x as f32 + 0.5;
            // Signed distance to a rounded square covering the whole canvas.
            let half = n as f32 / 2.0;
            let cx = fx - half;
            let cy = y - half;
            let qx = (cx.abs() - (half - radius)).max(0.0);
            let qy = (cy.abs() - (half - radius)).max(0.0);
            let d = (qx * qx + qy * qy).sqrt() - radius;
            if d > 0.5 {
                continue; // transparent corner
            }
            let edge = (0.5 - d).clamp(0.0, 1.0);
            // Accent #005FB8 with a white dot, matching the in-app title-bar mark.
            let dist_dot = ((fx - half).powi(2) + (y - half).powi(2)).sqrt();
            let dot = (dot_radius - dist_dot + 0.5).clamp(0.0, 1.0);
            let (r, g, b) = (
                (0x00 as f32 * (1.0 - dot) + 255.0 * dot) as u8,
                (0x5F as f32 * (1.0 - dot) + 255.0 * dot) as u8,
                (0xB8 as f32 * (1.0 - dot) + 255.0 * dot) as u8,
            );
            let a = (edge * 255.0).round() as u8;
            let i = (row * ICON_SIZE + x) * 4;
            pixels[i] = (b as f32 * edge) as u8;
            pixels[i + 1] = (g as f32 * edge) as u8;
            pixels[i + 2] = (r as f32 * edge) as u8;
            pixels[i + 3] = a;
        }
    }
    pixels
}

fn build_ico() -> Vec<u8> {
    let pixels = render_pixels();
    let mask_row = ICON_SIZE.div_ceil(32) * 4; // 4 bytes, 32-bit aligned
    let mask = vec![0u8; mask_row * ICON_SIZE];
    let mut dib = Vec::with_capacity(40 + pixels.len() + mask.len());
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(ICON_SIZE as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&((ICON_SIZE * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&0u32.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&[0u8; 16]); // resolution/colors
    dib.extend_from_slice(&pixels);
    dib.extend_from_slice(&mask);

    let mut ico = Vec::with_capacity(22 + dib.len());
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    ico.extend_from_slice(&1u16.to_le_bytes()); // count
    ico.push(ICON_SIZE as u8); // width
    ico.push(ICON_SIZE as u8); // height
    ico.push(0); // color count
    ico.push(0); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // planes
    ico.extend_from_slice(&32u16.to_le_bytes()); // bit count
    ico.extend_from_slice(&(dib.len() as u32).to_le_bytes()); // bytes in resource
    ico.extend_from_slice(&22u32.to_le_bytes()); // image offset
    ico.extend_from_slice(&dib);
    ico
}

/// Top-down BGRA pixels for GPUI's `RenderImage` (row 0 = top).
fn render_ui_pixels() -> Vec<u8> {
    let bottom_up = render_pixels();
    let row = ICON_SIZE * 4;
    let mut top_down = vec![0u8; bottom_up.len()];
    for r in 0..ICON_SIZE {
        let src = (ICON_SIZE - 1 - r) * row;
        top_down[r * row..(r + 1) * row].copy_from_slice(&bottom_up[src..src + row]);
    }
    top_down
}

static UI_ICON: OnceLock<std::sync::Arc<gpui::RenderImage>> = OnceLock::new();

/// The QRecord icon as a GPUI image, for the title bar and the main window.
pub fn ui_icon() -> std::sync::Arc<gpui::RenderImage> {
    UI_ICON
        .get_or_init(|| {
            let image =
                image::RgbaImage::from_raw(ICON_SIZE as u32, ICON_SIZE as u32, render_ui_pixels())
                    .expect("32x32 icon buffer");
            std::sync::Arc::new(gpui::RenderImage::new(vec![image::Frame::new(image)]))
        })
        .clone()
}

static ICON_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Write the icon into `dir` (once per process) and return its path.
pub fn ensure_icon_file(dir: &Path) -> PathBuf {
    if let Some(p) = ICON_PATH.get() {
        return p.clone();
    }
    let path = dir.join("qrecord.ico");
    if std::fs::create_dir_all(dir).is_ok() {
        let _ = std::fs::write(&path, build_ico());
    }
    let _ = ICON_PATH.set(path.clone());
    path
}

/// Create an HICON from the generated `.ico` (0 on failure).
pub fn load_icon(dir: &Path) -> *mut c_void {
    let path = ensure_icon_file(dir);
    if !path.exists() {
        return std::ptr::null_mut();
    }
    let w = wide(&path);
    unsafe {
        LoadImageW(
            std::ptr::null_mut(),
            w.as_ptr(),
            IMAGE_ICON,
            ICON_SIZE as i32,
            ICON_SIZE as i32,
            LR_LOADFROMFILE,
        )
    }
}

/// Set small + big icons on a window (title bar, Alt+Tab, taskbar).
pub fn apply_window_icon(hwnd: *mut c_void, dir: &Path) -> bool {
    let hicon = load_icon(dir);
    if hicon.is_null() {
        return false;
    }
    unsafe {
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL, hicon as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_BIG, hicon as isize);
    }
    true
}
