//! One-shot GDI screen grab for the region selection overlay (the frozen
//! desktop frame behind the dim scrim). WGC remains the capture engine for
//! recordings; this is only the still image the overlay displays.
//!
//! Output is top-down 32-bit BGRA — the byte order GPUI's `RenderImage` expects
//! in its frames, so it can be handed over without a conversion pass.

use std::ffi::c_void;

#[repr(C)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pels_per_meter: i32,
    y_pels_per_meter: i32,
    clr_used: u32,
    clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [u32; 1],
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: *mut c_void) -> *mut c_void;
    fn CreateCompatibleBitmap(hdc: *mut c_void, width: i32, height: i32) -> *mut c_void;
    fn SelectObject(hdc: *mut c_void, obj: *mut c_void) -> *mut c_void;
    fn BitBlt(
        dst: *mut c_void,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        src: *mut c_void,
        sx: i32,
        sy: i32,
        rop: u32,
    ) -> i32;
    fn GetDIBits(
        hdc: *mut c_void,
        bmp: *mut c_void,
        start: u32,
        lines: u32,
        bits: *mut c_void,
        info: *mut BitmapInfo,
        usage: u32,
    ) -> i32;
    fn DeleteObject(obj: *mut c_void) -> i32;
    fn DeleteDC(hdc: *mut c_void) -> i32;
}

const SRCCOPY: u32 = 0x00CC_0020;
const DIB_RGB_COLORS: u32 = 0;

/// Grab the primary display. Returns `(width, height, top_down_bgra)`.
pub fn grab_primary_screen() -> Result<(u32, u32, Vec<u8>), String> {
    unsafe {
        let w = GetSystemMetrics(0); // SM_CXSCREEN
        let h = GetSystemMetrics(1); // SM_CYSCREEN
        if w <= 0 || h <= 0 {
            return Err(format!("unexpected screen metrics {w}x{h}"));
        }
        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return Err("GetDC(NULL) failed".into());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bitmap = CreateCompatibleBitmap(screen_dc, w, h);
        if mem_dc.is_null() || bitmap.is_null() {
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return Err("could not create GDI bitmap".into());
        }
        let old = SelectObject(mem_dc, bitmap);
        let copied = BitBlt(mem_dc, 0, 0, w, h, screen_dc, 0, 0, SRCCOPY);
        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut info = BitmapInfo {
            header: BitmapInfoHeader {
                size: 40,
                width: w,
                height: -h, // negative height = top-down rows
                planes: 1,
                bit_count: 32,
                compression: 0, // BI_RGB
                size_image: 0,
                x_pels_per_meter: 0,
                y_pels_per_meter: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };
        let lines = if copied != 0 {
            GetDIBits(
                mem_dc,
                bitmap,
                0,
                h as u32,
                pixels.as_mut_ptr() as *mut c_void,
                &mut info,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };
        SelectObject(mem_dc, old);
        DeleteObject(bitmap);
        DeleteDC(mem_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        if copied == 0 || lines == 0 {
            return Err("BitBlt/GetDIBits failed".into());
        }
        // GetDIBits with 32-bit BI_RGB yields 0x00RRGGBB in memory as B,G,R,0;
        // force alpha to opaque so GPUI treats every pixel as fully visible.
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 0xFF;
        }
        Ok((w as u32, h as u32, pixels))
    }
}
