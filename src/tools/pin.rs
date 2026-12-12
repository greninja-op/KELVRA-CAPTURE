//! Pinned captures: a borderless window above every other window showing one capture, for keeping a reference in
//! view while working. Shown at 100 percent (scaled down to fit 80 percent of the monitor when larger), with rounded
//! corners and a hairline outline. Drag anywhere to move it, turn the wheel to zoom around the pointer, double-click
//! or press Esc to close. Hovering shows Copy and Close at the top right. Any number of pins can be open.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::ui::{self, Fonts, Hits, Kind};

const TIMER_COPIED: usize = 1;
/// The largest side a zoomed pin may reach, in pixels, so a zoom never asks for a huge bitmap.
const MAX_SIDE: f64 = 12_000.0;
/// The smallest side a pin may shrink to.
const MIN_SIDE: f64 = 48.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Copy,
    Close,
}

struct Pin {
    hwnd: HWND,
    path: PathBuf,
    image: Dib,
    zoom: f64,
    scale: f64,
    fonts: Fonts,
    hits: Hits<Hit>,
    /// The pointer is over the pin: the Copy and Close bar is shown.
    hover: bool,
    tracking: bool,
    /// A press on a bar button, fired on release over the same button.
    press: Option<Hit>,
    /// Moving: the pointer and the window's top-left corner, in screen pixels, when the drag started.
    drag: Option<(POINT, POINT)>,
    /// Top-left corner of the window, in screen pixels.
    pos: POINT,
    /// Copy finished a moment ago: the button reads "Copied".
    copied: bool,
}

thread_local! {
    static PINS: RefCell<HashMap<isize, Pin>> = RefCell::new(HashMap::new());
}

/// Signed distance, in pixels, from the centre of pixel (x, y) to the edge of a `w` x `h` rectangle with corners of
/// radius `r`: positive inside, negative outside.
pub(super) fn edge_distance(x: i32, y: i32, w: i32, h: i32, r: f64) -> f64 {
    let (px, py) = (x as f64 + 0.5, y as f64 + 0.5);
    let (w, h) = (w as f64, h as f64);
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let qx = (r - px).max(px - (w - r)).max(0.0);
    let qy = (r - py).max(py - (h - r)).max(0.0);
    if qx > 0.0 && qy > 0.0 {
        r - (qx * qx + qy * qy).sqrt()
    } else {
        px.min(w - px).min(py).min(h - py)
    }
}

/// The size a `w` x `h` image is shown at first: 100 percent, or smaller to fit 80 percent of `area`.
pub(super) fn initial_zoom(w: i32, h: i32, area: RECT) -> f64 {
    let (aw, ah) = ((area.right - area.left) as f64 * 0.8, (area.bottom - area.top) as f64 * 0.8);
    if w <= 0 || h <= 0 || aw <= 0.0 || ah <= 0.0 {
        return 1.0;
    }
    (aw / w as f64).min(ah / h as f64).min(1.0)
}

/// The zoom after `notches` wheel notches (positive zooms in), kept between `MIN_SIDE` and `MAX_SIDE` for the
/// image's sides.
pub(super) fn wheel_zoom(zoom: f64, notches: f64, w: i32, h: i32) -> f64 {
    let next = zoom * 1.2f64.powf(notches);
    let (big, small) = (w.max(h).max(1) as f64, w.min(h).max(1) as f64);
    let lo = (MIN_SIDE / small).min(1.0);
    let hi = (MAX_SIDE / big).max(lo);
    next.clamp(lo, hi)
}

/// Where the window's top-left corner goes so the image point under `pointer` stays under it after the zoom changes
/// from `old` to `new`.
pub(super) fn zoom_origin(pos: POINT, pointer: POINT, old: f64, new: f64) -> POINT {
    let k = new / old;
    POINT { x: pointer.x - ((pointer.x - pos.x) as f64 * k).round() as i32, y: pointer.y - ((pointer.y - pos.y) as f64 * k).round() as i32 }
}

/// Pins the capture at `path` above all windows. A file that cannot be read is reported with a notification.
pub fn pin(path: &Path) {
    if let Err(e) = open(path) {
        crate::notify("The capture could not be pinned", &e);
    }
}

impl Pin {
    fn new(hwnd: HWND, path: PathBuf, image: Dib, zoom: f64, scale: f64, pos: POINT) -> Pin {
        Pin { hwnd, path, image, zoom, scale, fonts: Fonts::new(scale), hits: Hits::default(), hover: false, tracking: false, press: None, drag: None, pos, copied: false }
    }

    fn size(&self) -> (i32, i32) {
        (((self.image.width as f64 * self.zoom).round() as i32).max(1), ((self.image.height as f64 * self.zoom).round() as i32).max(1))
    }

    /// Draws the pin into a premultiplied BGRA bitmap for `UpdateLayeredWindow`: the image, the hover bar, then the
    /// rounded outline and transparent corners.
    fn render(&mut self) -> Option<Dib> {
        let (w, h) = self.size();
        let mut dib = Dib::new(w, h)?;
        ui::blit(dib.dc, &self.image, ui::rect(0, 0, w, h), ui::rect(0, 0, self.image.width, self.image.height));
        self.hits.clear();
        if self.hover {
            let f = &self.fonts;
            let dc = dib.dc;
            let copy = if self.copied { "Copied" } else { "Copy" };
            let pad = f.px(4);
            let gap = f.px(4);
            let wc = ui::button_width(f, dc, copy, Kind::Secondary);
            let wx = ui::button_width(f, dc, "Close", Kind::Secondary);
            let bar_w = wc + wx + gap + pad * 2;
            let bar_h = f.px(36) + pad * 2;
            let right = w - f.px(8);
            let top = f.px(8);
            gdi::rounded(dc, ui::rect(right - bar_w, top, right, top + bar_h), gdi::BG_PANEL, gdi::BG_PANEL, f.px(12));
            ui::button(f, dc, &mut self.hits, right - pad, top + pad, "Close", Hit::Close, Kind::Secondary, true);
            ui::button(f, dc, &mut self.hits, right - pad - wx - gap, top + pad, copy, Hit::Copy, Kind::Secondary, true);
        }
        shape(&mut dib, (8.0 * self.scale).round());
        Some(dib)
    }

    /// Puts the current rendering on screen at `pos`.
    fn present(&mut self) {
        let Some(dib) = self.render() else { return };
        let size = SIZE { cx: dib.width, cy: dib.height };
        let src = POINT::default();
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        unsafe {
            let _ = UpdateLayeredWindow(self.hwnd, None, Some(&self.pos), Some(&size), Some(dib.dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
        }
    }
}

/// Rounds the corners (transparent outside, smooth edge), draws the one-pixel `BORDER` outline along the edge and
/// premultiplies every pixel by its alpha, as layered windows expect.
fn shape(dib: &mut Dib, radius: f64) {
    let (w, h) = (dib.width, dib.height);
    let (br, bg, bb) = ((gdi::BORDER.0 & 0xFF) as f64, ((gdi::BORDER.0 >> 8) & 0xFF) as f64, ((gdi::BORDER.0 >> 16) & 0xFF) as f64);
    let near = radius.ceil() as i32 + 2;
    let px = super::dib_pixels_mut(dib);
    for y in 0..h {
        let edge_row = y < near || y >= h - near;
        for x in 0..w {
            let i = (y as usize * w as usize + x as usize) * 4;
            if !edge_row && x >= 2 && x < w - 2 {
                px[i + 3] = 255;
                continue;
            }
            let d = edge_distance(x, y, w, h, radius);
            let alpha = (d + 0.5).clamp(0.0, 1.0);
            let line = (1.5 - d).clamp(0.0, 1.0);
            let mix = |c: u8, b: f64| ((c as f64 * (1.0 - line) + b * line) * alpha).round() as u8;
            px[i] = mix(px[i], bb);
            px[i + 1] = mix(px[i + 1], bg);
            px[i + 2] = mix(px[i + 2], br);
            px[i + 3] = (alpha * 255.0).round() as u8;
        }
    }
}

fn open(path: &Path) -> Result<(), String> {
    let (bgra, iw, ih, _) = crate::share::read_bgra(path)?;
    let image = Dib::from_bgra(&bgra, iw as i32, ih as i32).ok_or("Not enough memory to pin this capture.")?;
    drop(bgra);
    let area = super::work_area_at_cursor();
    let zoom = initial_zoom(iw as i32, ih as i32, area);
    let (w, h) = (((iw as f64 * zoom).round() as i32).max(1), ((ih as f64 * zoom).round() as i32).max(1));
    // Each new pin is offset a little from the last, so pins opened in a row do not hide each other.
    let n = PINS.with(|p| p.borrow().len()) as i32 % 8;
    let pos = POINT { x: area.left + (area.right - area.left - w) / 2 + n * 24, y: area.top + (area.bottom - area.top - h) / 2 + n * 24 };
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_SIZEALL).unwrap_or_default(),
            lpszClassName: w!("KelvraCapturePin"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("KelvraCapturePin"),
            w!("KELVRA Capture pin"),
            WS_POPUP,
            pos.x,
            pos.y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The pin window could not open: {e}"))?;
        let mut p = Pin::new(hwnd, path.to_path_buf(), image, zoom, super::window_scale(hwnd), pos);
        p.present();
        PINS.with(|pins| pins.borrow_mut().insert(hwnd.0 as isize, p));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
    Ok(())
}

/// Runs `f` on the pin of `hwnd`. Returns `None` for an unknown window, or when the pins are already being used
/// further up the stack (a message Windows sends while a pin is being drawn or moved).
fn with_pin<R>(hwnd: HWND, f: impl FnOnce(&mut Pin) -> R) -> Option<R> {
    PINS.with(|p| p.try_borrow_mut().ok()?.get_mut(&(hwnd.0 as isize)).map(f))
}

/// Posted to a pin to apply a DPI change that arrived while the pin was busy. `wparam` is the new DPI.
const WM_APP_PIN_DPI: u32 = WM_APP + 60;

fn close(hwnd: HWND) {
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

fn copy(hwnd: HWND) {
    let Some(path) = with_pin(hwnd, |p| p.path.clone()) else { return };
    let result = crate::share::read_bgra(&path).and_then(|(bgra, w, h, bytes)| {
        let png = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png")).then_some(bytes);
        crate::share::copy_image(hwnd, &bgra, w, h, png.as_deref())
    });
    match result {
        Ok(()) => {
            with_pin(hwnd, |p| {
                p.copied = true;
                p.present();
            });
            unsafe {
                SetTimer(Some(hwnd), TIMER_COPIED, 1500, None);
            }
        }
        Err(e) => crate::notify("The capture could not be copied", &e),
    }
}

fn screen_cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            let p = ui::point(lp);
            let moved = with_pin(hwnd, |pin| {
                if !pin.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    pin.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                if let Some((start, origin)) = pin.drag {
                    let now = screen_cursor();
                    pin.pos = POINT { x: origin.x + now.x - start.x, y: origin.y + now.y - start.y };
                    return Some(pin.pos);
                }
                let hover = pin.hits.at(p);
                if !pin.hover || hover != pin.hits.hover {
                    pin.hover = true;
                    pin.hits.hover = hover;
                    pin.present();
                }
                None
            })
            .flatten();
            if let Some(pos) = moved {
                let _ = SetWindowPos(hwnd, None, pos.x, pos.y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            return LRESULT(0);
        }
        0x02A3 => {
            // WM_MOUSELEAVE
            with_pin(hwnd, |pin| {
                pin.tracking = false;
                if pin.drag.is_none() {
                    pin.hover = false;
                    pin.hits.hover = None;
                    pin.present();
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let p = ui::point(lp);
            with_pin(hwnd, |pin| match pin.hits.at(p) {
                Some(hit) => pin.press = Some(hit),
                None => pin.drag = Some((screen_cursor(), pin.pos)),
            });
            let _ = SetCapture(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let p = ui::point(lp);
            let fire = with_pin(hwnd, |pin| {
                pin.drag = None;
                let pressed = pin.press.take()?;
                (pin.hits.at(p) == Some(pressed)).then_some(pressed)
            })
            .flatten();
            let _ = ReleaseCapture();
            match fire {
                Some(Hit::Copy) => copy(hwnd),
                Some(Hit::Close) => close(hwnd),
                None => {}
            }
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let p = ui::point(lp);
            if with_pin(hwnd, |pin| pin.hits.at(p)).flatten().is_none() {
                close(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as f64;
            let pointer = ui::point(lp); // Screen coordinates for wheel messages.
            with_pin(hwnd, |pin| {
                let next = wheel_zoom(pin.zoom, delta / 120.0, pin.image.width, pin.image.height);
                if (next - pin.zoom).abs() > 1e-9 {
                    pin.pos = zoom_origin(pin.pos, pointer, pin.zoom, next);
                    pin.zoom = next;
                    pin.present();
                }
            });
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            if wp.0 as u16 == VK_ESCAPE.0 {
                close(hwnd);
            }
            return LRESULT(0);
        }
        WM_TIMER => {
            if wp.0 == TIMER_COPIED {
                let _ = KillTimer(Some(hwnd), TIMER_COPIED);
                with_pin(hwnd, |pin| {
                    pin.copied = false;
                    pin.present();
                });
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            with_pin(hwnd, |pin| {
                pin.drag = None;
                pin.press = None;
            });
            return LRESULT(0);
        }
        WM_DPICHANGED | WM_APP_PIN_DPI => {
            // The image stays at its size in pixels; only the bar follows the new scale.
            let dpi = (wp.0 & 0xFFFF) as f64;
            let applied = with_pin(hwnd, |pin| {
                pin.scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
                pin.fonts = Fonts::new(pin.scale);
                pin.present();
            });
            if applied.is_none() && msg == WM_DPICHANGED {
                let _ = PostMessageW(Some(hwnd), WM_APP_PIN_DPI, WPARAM(wp.0 & 0xFFFF), LPARAM(0));
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_COPIED);
            PINS.with(|p| p.borrow_mut().remove(&(hwnd.0 as isize)));
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_are_round_and_edges_are_straight() {
        // Middle of the top edge: half a pixel inside.
        assert!((edge_distance(50, 0, 100, 60, 8.0) - 0.5).abs() < 1e-9);
        // The very corner pixel is outside the rounded corner.
        assert!(edge_distance(0, 0, 100, 60, 8.0) < 0.0);
        // Deep inside.
        assert!(edge_distance(50, 30, 100, 60, 8.0) > 20.0);
        // Symmetric.
        assert!((edge_distance(1, 2, 100, 60, 8.0) - edge_distance(98, 57, 100, 60, 8.0)).abs() < 1e-9);
    }

    #[test]
    fn large_captures_start_scaled_to_fit_and_small_ones_at_full_size() {
        let area = ui::rect(0, 0, 1920, 1040);
        assert_eq!(initial_zoom(800, 600, area), 1.0);
        let z = initial_zoom(3840, 2160, area);
        assert!((3840.0 * z) <= 1536.0 + 1e-6 && (2160.0 * z) <= 832.0 + 1e-6);
    }

    #[test]
    fn zoom_is_limited_and_keeps_the_point_under_the_pointer() {
        assert!((wheel_zoom(1.0, 1.0, 400, 300) - 1.2).abs() < 1e-9);
        assert!(wheel_zoom(1.0, -100.0, 400, 300) * 300.0 >= MIN_SIDE - 1e-6);
        assert!(wheel_zoom(1.0, 100.0, 400, 300) * 400.0 <= MAX_SIDE + 1e-6);
        // Pointer 100 px right of the window corner: after doubling it is 200 px right of the new corner.
        let o = zoom_origin(POINT { x: 500, y: 500 }, POINT { x: 600, y: 550 }, 1.0, 2.0);
        assert_eq!((o.x, o.y), (400, 450));
    }

    #[test]
    fn pins_render_off_screen() {
        crate::gdi::load_fonts();
        let (w, h) = (520u32, 340u32);
        let bgra = crate::tools::render::synthetic_frame(w, h);
        let image = Dib::from_bgra(&bgra, w as i32, h as i32).unwrap();
        let mut p = Pin::new(HWND::default(), PathBuf::from("x.png"), image, 1.0, 1.0, POINT::default());
        let dib = p.render().unwrap();
        // Corners transparent, middle opaque, edge carries the outline colour (premultiplied, alpha 255).
        let px = crate::tools::dib_pixels(&dib);
        assert_eq!(px[3], 0);
        let mid = ((170 * w + 260) * 4) as usize;
        assert_eq!(px[mid + 3], 255);
        let top = ((260) * 4) as usize;
        assert_eq!(&px[top..top + 4], &[0x3F, 0x43, 0x45, 255]);
        crate::tools::render::write(&dib, "pin");
        p.hover = true;
        p.hits.hover = Some(Hit::Close);
        let dib = p.render().unwrap();
        crate::tools::render::write(&dib, "pin-hover");
    }
}
