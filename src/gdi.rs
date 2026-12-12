//! Drawing helpers on plain Win32 GDI: KELVRA colors, the bundled Inter and JetBrains Mono fonts, a 32-bit DIB
//! surface, and small fill, border and text calls.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::*;

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

// KELVRA tokens (design-reference/reference.html).
pub const BG_PANEL: COLORREF = rgb(0x1A, 0x19, 0x18);
pub const BG_SIDEBAR: COLORREF = rgb(0x1E, 0x1E, 0x1C);
pub const BG_ACTIVE: COLORREF = rgb(0x3A, 0x38, 0x34);
pub const BG_HOVER: COLORREF = rgb(0x33, 0x31, 0x2D);
pub const BORDER: COLORREF = rgb(0x45, 0x43, 0x3F);
pub const TEXT: COLORREF = rgb(0xF5, 0xF1, 0xEA);
pub const TEXT_2: COLORREF = rgb(0xA3, 0x9E, 0x93);
pub const ACCENT: COLORREF = rgb(0xD9, 0x77, 0x57);
pub const ACCENT_HOVER: COLORREF = rgb(0xE0, 0x85, 0x67);
pub const BG_CANVAS: COLORREF = rgb(0x26, 0x26, 0x24);
pub const BG_ELEVATED: COLORREF = rgb(0x2E, 0x2D, 0x2A);
pub const LINE: COLORREF = rgb(0x33, 0x32, 0x30);
pub const TEXT_3: COLORREF = rgb(0x73, 0x6F, 0x66);
// Status taxonomy: dots plus text, never colour alone.
pub const STATUS_IDLE: COLORREF = rgb(0x8A, 0x86, 0x7E);
pub const STATUS_OK: COLORREF = rgb(0x10, 0xB9, 0x81);
pub const STATUS_BLOCKED: COLORREF = rgb(0xF5, 0x9E, 0x0B);
pub const STATUS_ERROR: COLORREF = rgb(0xEF, 0x44, 0x44);

static INTER: &[u8] = include_bytes!("../assets/Inter-Variable.ttf");
static MONO: &[u8] = include_bytes!("../assets/JetBrainsMono-Variable.ttf");

/// Makes the bundled fonts available to this process only. Nothing is installed on the system.
pub fn load_fonts() {
    for bytes in [INTER, MONO] {
        let mut count = 0u32;
        unsafe {
            let _ = AddFontMemResourceEx(bytes.as_ptr() as *const _, bytes.len() as u32, None, &mut count);
        }
    }
}

pub fn font(px: i32, weight: i32, mono: bool) -> HFONT {
    let face: PCWSTR = if mono { w!("JetBrains Mono") } else { w!("Inter") };
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 as u32) | (FF_DONTCARE.0 as u32),
            face,
        )
    }
}

/// A 32-bit top-down DIB selected into its own memory DC.
pub struct Dib {
    pub dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    pub bits: *mut u8,
    pub width: i32,
    pub height: i32,
}

impl Dib {
    pub fn new(width: i32, height: i32) -> Option<Dib> {
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) => b,
                Err(_) => {
                    let _ = DeleteDC(dc);
                    return None;
                }
            };
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            Some(Dib { dc, bitmap, old, bits: bits as *mut u8, width, height })
        }
    }

    /// A DIB holding a copy of `bgra` (width x height, 4 bytes per pixel, top row first).
    pub fn from_bgra(bgra: &[u8], width: i32, height: i32) -> Option<Dib> {
        let dib = Dib::new(width, height)?;
        let len = width as usize * height as usize * 4;
        if bgra.len() < len {
            return None;
        }
        unsafe { std::ptr::copy_nonoverlapping(bgra.as_ptr(), dib.bits, len) };
        Some(dib)
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

pub fn fill(dc: HDC, r: RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &r, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

/// A rectangle outline `width` pixels wide, drawn inside `r`.
pub fn outline(dc: HDC, r: RECT, color: COLORREF, width: i32) {
    for i in 0..width.max(1) {
        let inner = RECT { left: r.left + i, top: r.top + i, right: r.right - i, bottom: r.bottom - i };
        if inner.right - inner.left < 1 || inner.bottom - inner.top < 1 {
            break;
        }
        let edges = [
            RECT { left: inner.left, top: inner.top, right: inner.right, bottom: inner.top + 1 },
            RECT { left: inner.left, top: inner.bottom - 1, right: inner.right, bottom: inner.bottom },
            RECT { left: inner.left, top: inner.top, right: inner.left + 1, bottom: inner.bottom },
            RECT { left: inner.right - 1, top: inner.top, right: inner.right, bottom: inner.bottom },
        ];
        for e in edges {
            fill(dc, e, color);
        }
    }
}

/// A filled rounded rectangle with a one-pixel border.
pub fn rounded(dc: HDC, r: RECT, fill_color: COLORREF, border: COLORREF, radius: i32) {
    unsafe {
        let brush = CreateSolidBrush(fill_color);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_brush = SelectObject(dc, HGDIOBJ(brush.0));
        let old_pen = SelectObject(dc, HGDIOBJ(pen.0));
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

/// A rounded outline `width` pixels wide, with nothing filled inside.
pub fn rounded_border(dc: HDC, r: RECT, color: COLORREF, width: i32, radius: i32) {
    unsafe {
        let pen = CreatePen(PS_INSIDEFRAME, width.max(1), color);
        let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
        let old_pen = SelectObject(dc, HGDIOBJ(pen.0));
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

/// Draws `text` in `r` with `format` (DT_* flags). Returns the width the text needs when `measure` is set.
pub fn text(dc: HDC, text: &str, mut r: RECT, color: COLORREF, font: HFONT, format: DRAW_TEXT_FORMAT) -> RECT {
    if text.is_empty() {
        return RECT { left: r.left, top: r.top, right: r.left, bottom: r.top };
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, HGDIOBJ(font.0));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        DrawTextW(dc, &mut wide, &mut r, format);
        SelectObject(dc, old);
    }
    r
}

/// Width and height `text` needs in `font`.
pub fn measure(dc: HDC, s: &str, font: HFONT) -> (i32, i32) {
    let mut r = RECT { left: 0, top: 0, right: 10_000, bottom: 10_000 };
    let r = text(dc, s, r_mut(&mut r), TEXT, font, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
    (r.right - r.left, r.bottom - r.top)
}

fn r_mut(r: &mut RECT) -> RECT {
    *r
}

pub fn delete_font(f: HFONT) {
    unsafe {
        let _ = DeleteObject(HGDIOBJ(f.0));
    }
}
