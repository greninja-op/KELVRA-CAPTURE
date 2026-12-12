//! The extra tools of KELVRA Capture: pinning a capture on top of every window, a colour picker and a ruler on the
//! frozen screen, freeform (lasso) capture, a comparison window for two captures, and a review of a scrolling capture
//! before it is saved.
//!
//! Every window here belongs to the thread that opens it and is driven by that thread's message loop (the app's UI
//! thread). All drawing uses the KELVRA tokens in `gdi.rs` and the controls in `ui.rs`.

mod compare;
mod frozen;
mod pin;
mod review;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub use compare::compare;
pub use frozen::{color_picker, freeform, ruler};
pub use pin::pin;
pub use review::review_scroll;

use crate::gdi;
use crate::overlay::{Snip, WM_APP_SNIP_DONE};

/// Posts the result of a capture to `host` as `WM_APP_SNIP_DONE`, the same message the snip overlay sends. `None`
/// means cancelled. The box is freed here if the message cannot be posted.
fn post_snip(host: HWND, result: Option<Snip>) {
    let boxed = Box::into_raw(Box::new(result));
    unsafe {
        if PostMessageW(Some(host), WM_APP_SNIP_DONE, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

/// A horizontal dashed line from `x0` to `x1` on row `y`, `thick` pixels high.
fn dashed_h(dc: HDC, x0: i32, x1: i32, y: i32, thick: i32, dash: i32, gap: i32, color: windows::Win32::Foundation::COLORREF) {
    let mut x = x0;
    while x < x1 {
        let end = (x + dash).min(x1);
        gdi::fill(dc, RECT { left: x, top: y, right: end, bottom: y + thick.max(1) }, color);
        x = end + gap.max(1);
    }
}

/// A vertical dashed line from `y0` to `y1` on column `x`, `thick` pixels wide.
fn dashed_v(dc: HDC, x: i32, y0: i32, y1: i32, thick: i32, dash: i32, gap: i32, color: windows::Win32::Foundation::COLORREF) {
    let mut y = y0;
    while y < y1 {
        let end = (y + dash).min(y1);
        gdi::fill(dc, RECT { left: x, top: y, right: x + thick.max(1), bottom: end }, color);
        y = end + gap.max(1);
    }
}

/// A solid straight line from `a` to `b`.
fn line(dc: HDC, a: POINT, b: POINT, width: i32, color: windows::Win32::Foundation::COLORREF) {
    unsafe {
        let pen = CreatePen(PS_SOLID, width.max(1), color);
        let old = SelectObject(dc, HGDIOBJ(pen.0));
        let _ = MoveToEx(dc, a.x, a.y, None);
        let _ = LineTo(dc, b.x, b.y);
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

/// The pixels of a DIB as a slice, top row first.
fn dib_pixels(dib: &gdi::Dib) -> &[u8] {
    let len = dib.width.max(0) as usize * dib.height.max(0) as usize * 4;
    if dib.bits.is_null() || len == 0 {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(dib.bits, len) }
}

/// The pixels of a DIB as a mutable slice, top row first.
fn dib_pixels_mut(dib: &mut gdi::Dib) -> &mut [u8] {
    let len = dib.width.max(0) as usize * dib.height.max(0) as usize * 4;
    if dib.bits.is_null() || len == 0 {
        return &mut [];
    }
    unsafe { std::slice::from_raw_parts_mut(dib.bits, len) }
}

/// The display scale of a window (1.25 at 125 percent), 1.0 when Windows does not report one.
fn window_scale(hwnd: HWND) -> f64 {
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
    if dpi > 0 {
        dpi as f64 / 96.0
    } else {
        1.0
    }
}

/// The work area of the monitor under the pointer.
fn work_area_at_cursor() -> RECT {
    let mut p = POINT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p);
    }
    crate::screen::work_area_near(p)
}

/// The file name part of `path`, for labels.
fn file_label(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

/// Saves `bgra` as a PNG named `KELVRA Capture <stamp>.png` in `folder`, never overwriting a file. Returns its path.
fn save_png(folder: &std::path::Path, bgra: &[u8], width: u32, height: u32) -> Result<std::path::PathBuf, String> {
    let png = crate::save::encode_png(bgra, width, height)?;
    let name = crate::save::file_name(&crate::save::stamp_now(), |n| folder.join(n).exists());
    crate::save::write_atomic(folder, &name, &png)
}

#[cfg(test)]
pub(crate) mod render {
    //! Off-screen renders for checking layouts. They write PNGs only when `KC_RENDER_DIR` is set.

    /// A synthetic "desktop": soft gradients, a dark window with text bars, a few coloured blocks. No real capture.
    pub fn synthetic_frame(w: u32, h: u32) -> Vec<u8> {
        let mut px = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y as usize * w as usize + x as usize) * 4;
                let (r, g, b) = if x > w / 8 && x < w * 5 / 8 && y > h / 6 && y < h * 5 / 6 {
                    if y < h / 6 + 40 {
                        (0x1E, 0x1E, 0x1C)
                    } else if (y / 24) % 2 == 0 && x > w / 8 + 30 && x < w / 2 && (y % 24) < 10 {
                        (0xA3, 0x9E, 0x93)
                    } else {
                        (0x26, 0x26, 0x24)
                    }
                } else if x > w * 11 / 16 && x < w * 15 / 16 && y > h / 4 && y < h / 2 {
                    (0xD9, 0x77, 0x57)
                } else if x > w * 11 / 16 && x < w * 15 / 16 && y > h * 9 / 16 && y < h * 13 / 16 {
                    (0x10, 0xB9, 0x81)
                } else {
                    ((40 + x * 60 / w) as u8, (70 + y * 80 / h) as u8, (120 + (x + y) * 60 / (w + h)) as u8)
                };
                px[i] = b;
                px[i + 1] = g;
                px[i + 2] = r;
                px[i + 3] = 255;
            }
        }
        px
    }

    /// Writes a DIB to `<KC_RENDER_DIR>/<name>.png` when that variable is set.
    pub fn write(dib: &crate::gdi::Dib, name: &str) {
        let Some(dir) = std::env::var_os("KC_RENDER_DIR") else { return };
        let px = super::dib_pixels(dib).to_vec();
        let png = crate::save::encode_png(&px, dib.width as u32, dib.height as u32).expect("png");
        std::fs::write(std::path::Path::new(&dir).join(format!("{name}.png")), png).expect("write render");
    }
}
