//! The snip overlay: a topmost window over every monitor showing the frozen desktop, dimmed outside the selection.
//! Modes, as in Snipping Tool: Rectangle (drag and release), Window (click the highlighted window), Full screen
//! (the monitor under the toolbar), plus Scrolling (click a window or web page to capture its full length).
//! Window outlines are clipped to the work area, so the taskbar is never part of a window capture.
//! Esc or right-click cancels. Nothing is saved for a cancel or a tiny selection.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::geometry::{self, Rect};
use crate::screen::{self, Frame};

/// Posted to the app window when a snip ends. `lparam` is a `Box<Option<Snip>>` (None means cancelled).
pub const WM_APP_SNIP_DONE: u32 = WM_APP + 2;
/// Posted when the user picks a window for a scrolling capture. `lparam` is a `Box<ScrollTarget>`.
pub const WM_APP_SCROLL: u32 = WM_APP + 3;

pub struct Snip {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Keep the alpha channel when saving (freeform captures are transparent outside the drawn shape). Screen
    /// captures leave it false: their alpha byte is undefined and is saved as opaque.
    pub alpha: bool,
}

/// The window and the screen rectangle (its page area in a browser) a scrolling capture runs on.
pub struct ScrollTarget {
    pub hwnd: isize,
    pub area: RECT,
    pub scale: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Rectangle,
    Window,
    Full,
    Scroll,
}

#[derive(Clone, Copy, PartialEq)]
enum Button {
    Rectangle,
    Window,
    Full,
    Scroll,
    Cancel,
}

/// A window under the overlay, in overlay client pixels: its outline clipped to the work area, and the area a
/// scrolling capture would use (the web page in a browser).
struct WinInfo {
    hwnd: isize,
    outer: RECT,
    content: Option<RECT>,
}

struct State {
    hwnd: HWND,
    app: HWND,
    frame: Frame,
    bright: Dib,
    dim: Dib,
    back: Dib,
    mode: Mode,
    /// Drag start, in overlay client pixels.
    anchor: Option<POINT>,
    cursor: POINT,
    windows: Vec<WinInfo>,
    monitors: Vec<RECT>,
    hover_button: Option<Button>,
    scale: f64,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

thread_local! {
    /// The last dragged rectangle in screen pixels, for "Repeat last region".
    pub static LAST_REGION: std::cell::Cell<Option<RECT>> = const { std::cell::Cell::new(None) };
}

pub fn last_region() -> Option<RECT> {
    LAST_REGION.with(|l| l.get())
}

pub fn set_last_region(r: Option<RECT>) {
    LAST_REGION.with(|l| l.set(r));
}

pub fn is_open() -> bool {
    STATE.with(|s| s.borrow().is_some())
}

/// The frame darkened to 45 percent, for everything outside the selection. No blur.
fn darken(bgra: &[u8]) -> Vec<u8> {
    bgra.chunks_exact(4).flat_map(|p| [(p[0] as u16 * 45 / 100) as u8, (p[1] as u16 * 45 / 100) as u8, (p[2] as u16 * 45 / 100) as u8, 255]).collect()
}

pub fn open(app: HWND) -> Result<(), String> {
    if is_open() {
        return Ok(());
    }
    let frame = screen::capture()?;
    let (w, h) = (frame.width as i32, frame.height as i32);
    let bright = Dib::from_bgra(&frame.bgra, w, h).ok_or("Not enough memory to show the screen.")?;
    let dim = Dib::from_bgra(&darken(&frame.bgra), w, h).ok_or("Not enough memory to show the screen.")?;
    let back = Dib::new(w, h).ok_or("Not enough memory to show the screen.")?;
    let origin = POINT { x: frame.x, y: frame.y };
    let to_client = |r: RECT| RECT { left: r.left - origin.x, top: r.top - origin.y, right: r.right - origin.x, bottom: r.bottom - origin.y };
    let windows = screen::windows_in_z_order()
        .into_iter()
        .map(|(hwnd, outer)| {
            let handle = HWND(hwnd as *mut _);
            let clipped = crate::target::intersect(outer, crate::screen::work_area_near(POINT { x: (outer.left + outer.right) / 2, y: (outer.top + outer.bottom) / 2 })).unwrap_or(outer);
            WinInfo { hwnd, outer: to_client(clipped), content: crate::target::window_rect(handle).map(to_client) }
        })
        .collect();
    let monitors = screen::monitors().into_iter().map(to_client).collect();

    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            lpszClassName: w!("KelvraCaptureOverlay"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("KelvraCaptureOverlay"),
            w!("KELVRA Capture"),
            WS_POPUP,
            frame.x,
            frame.y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The capture overlay could not open: {e}"))?;
        let scale = GetDpiForWindow(hwnd) as f64 / 96.0;
        let cursor = POINT { x: cursor.x - origin.x, y: cursor.y - origin.y };
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                hwnd,
                app,
                frame,
                bright,
                dim,
                back,
                mode: Mode::Rectangle,
                anchor: None,
                cursor,
                windows,
                monitors,
                hover_button: None,
                scale: if scale > 0.0 { scale } else { 1.0 },
            })
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        // A background app may not take the foreground directly. A synthetic no-op key press makes this process the
        // last one to send input, which Windows requires before SetForegroundWindow succeeds.
        crate::hook::nudge_foreground();
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        let _ = UpdateWindow(hwnd);
    }
    Ok(())
}

fn close() -> Option<State> {
    let taken = STATE.with(|s| s.borrow_mut().take());
    if let Some(st) = taken.as_ref() {
        unsafe {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(st.hwnd);
        }
    }
    taken
}

fn finish(result: Option<Snip>) {
    if let Some(st) = close() {
        let boxed = Box::into_raw(Box::new(result));
        unsafe {
            if PostMessageW(Some(st.app), WM_APP_SNIP_DONE, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                drop(Box::from_raw(boxed));
            }
        }
    }
}

/// Closes the overlay and asks the app to run a scrolling capture on the window under `p`.
fn finish_scroll(p: POINT) {
    let target = STATE.with(|s| {
        let b = s.borrow();
        let st = b.as_ref()?;
        let win = st.windows.iter().find(|w| contains(&w.outer, p))?;
        let area = win.content.unwrap_or(win.outer);
        let origin = POINT { x: st.frame.x, y: st.frame.y };
        Some(ScrollTarget {
            hwnd: win.hwnd,
            area: RECT { left: area.left + origin.x, top: area.top + origin.y, right: area.right + origin.x, bottom: area.bottom + origin.y },
            scale: st.scale,
        })
    });
    let Some(target) = target else { return };
    if let Some(st) = close() {
        let boxed = Box::into_raw(Box::new(target));
        unsafe {
            if PostMessageW(Some(st.app), WM_APP_SCROLL, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                drop(Box::from_raw(boxed));
            }
        }
    }
}

fn crop(frame: &Frame, r: RECT) -> Option<Snip> {
    let bounds = Rect { x: 0, y: 0, w: frame.width, h: frame.height };
    let want = Rect { x: r.left, y: r.top, w: (r.right - r.left).max(0) as u32, h: (r.bottom - r.top).max(0) as u32 };
    let clipped = geometry::clamp_to(want, bounds)?;
    if !geometry::is_usable(clipped) {
        return None;
    }
    let bgra = geometry::crop_rgba(&frame.bgra, frame.width, frame.height, clipped)?;
    Some(Snip { bgra, width: clipped.w, height: clipped.h, alpha: false })
}

/// Crops a screen rectangle out of a frame taken by `screen::capture`. Used by Win+PrtScn.
pub fn crop_screen(frame: &Frame, r: RECT) -> Option<Snip> {
    crop(frame, RECT { left: r.left - frame.x, top: r.top - frame.y, right: r.right - frame.x, bottom: r.bottom - frame.y })
}

fn selection(st: &State) -> Option<RECT> {
    match st.mode {
        Mode::Rectangle => {
            let a = st.anchor?;
            let r = geometry::from_drag((a.x, a.y), (st.cursor.x, st.cursor.y));
            Some(RECT { left: r.x, top: r.y, right: r.x + r.w as i32, bottom: r.y + r.h as i32 })
        }
        Mode::Window => st.windows.iter().find(|w| contains(&w.outer, st.cursor)).map(|w| w.outer),
        Mode::Scroll => st.windows.iter().find(|w| contains(&w.outer, st.cursor)).map(|w| w.content.unwrap_or(w.outer)),
        Mode::Full => monitor_at(st, toolbar_center(st)),
    }
}

fn contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

fn monitor_at(st: &State, p: POINT) -> Option<RECT> {
    st.monitors.iter().find(|m| contains(m, p)).or_else(|| st.monitors.first()).copied()
}

fn px(st: &State, v: i32) -> i32 {
    (v as f64 * st.scale).round() as i32
}

const BUTTONS: [Button; 5] = [Button::Rectangle, Button::Window, Button::Full, Button::Scroll, Button::Cancel];

/// The toolbar sits at the top center of the monitor the pointer was on when the snip started.
fn toolbar(st: &State) -> (RECT, Vec<(Button, RECT)>) {
    let mon = st
        .monitors
        .iter()
        .find(|m| contains(m, st.cursor))
        .or_else(|| st.monitors.first())
        .copied()
        .unwrap_or(RECT { left: 0, top: 0, right: st.frame.width as i32, bottom: st.frame.height as i32 });
    let (bw, bh, gap, pad) = (px(st, 96), px(st, 32), px(st, 4), px(st, 6));
    let width = pad * 2 + bw * BUTTONS.len() as i32 + gap * (BUTTONS.len() as i32 - 1);
    let left = mon.left + (mon.right - mon.left - width) / 2;
    let top = mon.top + px(st, 16);
    let bar = RECT { left, top, right: left + width, bottom: top + bh + pad * 2 };
    let items = BUTTONS
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let x = left + pad + i as i32 * (bw + gap);
            (*b, RECT { left: x, top: top + pad, right: x + bw, bottom: top + pad + bh })
        })
        .collect();
    (bar, items)
}

fn toolbar_center(st: &State) -> POINT {
    let (bar, _) = toolbar(st);
    POINT { x: (bar.left + bar.right) / 2, y: (bar.top + bar.bottom) / 2 }
}

fn button_at(st: &State, p: POINT) -> Option<Button> {
    let (bar, items) = toolbar(st);
    if !contains(&bar, p) {
        return None;
    }
    items.into_iter().find(|(_, r)| contains(r, p)).map(|(b, _)| b)
}

fn label(b: Button) -> &'static str {
    match b {
        Button::Rectangle => "Rectangle",
        Button::Window => "Window",
        Button::Full => "Full screen",
        Button::Scroll => "Scrolling",
        Button::Cancel => "Cancel",
    }
}

fn hint(mode: Mode) -> &'static str {
    match mode {
        Mode::Rectangle => "Drag to capture an area. Esc cancels.",
        Mode::Window => "Click a window to capture it.",
        Mode::Full => "Capturing the screen.",
        Mode::Scroll => "Click a page to capture its full length. Esc stops.",
    }
}

fn paint(st: &State, dc: HDC) {
    let (w, h) = (st.frame.width as i32, st.frame.height as i32);
    let back = st.back.dc;
    unsafe {
        let _ = BitBlt(back, 0, 0, w, h, Some(st.dim.dc), 0, 0, SRCCOPY);
        if let Some(r) = selection(st) {
            let _ = BitBlt(back, r.left, r.top, r.right - r.left, r.bottom - r.top, Some(st.bright.dc), r.left, r.top, SRCCOPY);
            gdi::outline(back, RECT { left: r.left - 1, top: r.top - 1, right: r.right + 1, bottom: r.bottom + 1 }, gdi::ACCENT, px(st, 1).max(1));
            // Size readout in device pixels, as the saved file will be (for Scrolling, the visible part).
            let text = format!("{} \u{00D7} {}", r.right - r.left, r.bottom - r.top);
            let mono = gdi::font(px(st, 12), 500, true);
            let (tw, th) = gdi::measure(back, &text, mono);
            let pad = px(st, 6);
            let top = if r.top - th - pad * 2 - px(st, 6) > 0 { r.top - th - pad * 2 - px(st, 6) } else { r.bottom + px(st, 6) };
            let tag = RECT { left: r.left, top, right: r.left + tw + pad * 2, bottom: top + th + pad * 2 };
            gdi::rounded(back, tag, gdi::BG_SIDEBAR, gdi::BORDER, px(st, 6));
            gdi::text(back, &text, RECT { left: tag.left + pad, top: tag.top + pad, right: tag.right, bottom: tag.bottom }, gdi::TEXT, mono, DT_SINGLELINE | DT_NOPREFIX);
            gdi::delete_font(mono);
        }

        let (bar, items) = toolbar(st);
        gdi::rounded(back, bar, gdi::BG_PANEL, gdi::BORDER, px(st, 10));
        let ui = gdi::font(px(st, 13), 500, false);
        for (b, r) in items {
            let active = matches!(
                (b, st.mode),
                (Button::Rectangle, Mode::Rectangle) | (Button::Window, Mode::Window) | (Button::Full, Mode::Full) | (Button::Scroll, Mode::Scroll)
            );
            let hover = st.hover_button == Some(b);
            if active || hover {
                gdi::rounded(back, r, if active { gdi::BG_ACTIVE } else { gdi::BG_HOVER }, if active { gdi::ACCENT } else { gdi::BG_HOVER }, px(st, 8));
            }
            gdi::text(back, label(b), r, if active { gdi::TEXT } else { gdi::TEXT_2 }, ui, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        }
        gdi::delete_font(ui);

        if st.anchor.is_none() {
            let small = gdi::font(px(st, 12), 400, false);
            let text = hint(st.mode);
            let (tw, th) = gdi::measure(back, text, small);
            let pad = px(st, 8);
            let cx = (bar.left + bar.right) / 2;
            let r = RECT { left: cx - tw / 2 - pad, top: bar.bottom + px(st, 8), right: cx + tw / 2 + pad, bottom: bar.bottom + px(st, 8) + th + pad };
            gdi::rounded(back, r, gdi::BG_SIDEBAR, gdi::BORDER, px(st, 8));
            gdi::text(back, text, r, gdi::TEXT_2, small, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            gdi::delete_font(small);
        }

        let _ = BitBlt(dc, 0, 0, w, h, Some(back), 0, 0, SRCCOPY);
    }
}

fn point(lp: LPARAM) -> POINT {
    POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 }
}

fn redraw(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

enum Click {
    Button(Button),
    Snip(Option<Snip>),
    Scroll(POINT),
    Nothing,
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            STATE.with(|s| {
                if let Some(st) = s.borrow().as_ref() {
                    paint(st, dc);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let over_bar = STATE.with(|s| {
                s.borrow().as_ref().map(|st| {
                    let mut p = POINT::default();
                    let _ = GetCursorPos(&mut p);
                    let p = POINT { x: p.x - st.frame.x, y: p.y - st.frame.y };
                    (contains(&toolbar(st).0, p), st.mode)
                })
            });
            let cursor = match over_bar {
                Some((true, _)) => IDC_ARROW,
                Some((false, Mode::Window | Mode::Scroll)) => IDC_HAND,
                _ => IDC_CROSS,
            };
            SetCursor(LoadCursorW(None, cursor).ok());
            return LRESULT(1);
        }
        WM_MOUSEMOVE => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.cursor = point(lp);
                    st.hover_button = if st.anchor.is_none() { button_at(st, st.cursor) } else { None };
                }
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let p = point(lp);
            let action = STATE.with(|s| {
                let mut b = s.borrow_mut();
                let Some(st) = b.as_mut() else { return Click::Nothing };
                st.cursor = p;
                if let Some(button) = button_at(st, p) {
                    return Click::Button(button);
                }
                match st.mode {
                    Mode::Rectangle => {
                        st.anchor = Some(p);
                        let _ = SetCapture(hwnd);
                        Click::Nothing
                    }
                    Mode::Window | Mode::Full => Click::Snip(selection(st).and_then(|r| crop(&st.frame, r))),
                    Mode::Scroll => Click::Scroll(p),
                }
            });
            match action {
                Click::Button(Button::Cancel) => finish(None),
                Click::Button(Button::Full) => {
                    let snip = STATE.with(|s| {
                        let mut b = s.borrow_mut();
                        let st = b.as_mut()?;
                        st.mode = Mode::Full;
                        selection(st).and_then(|r| crop(&st.frame, r))
                    });
                    finish(snip);
                }
                Click::Button(button) => {
                    STATE.with(|s| {
                        if let Some(st) = s.borrow_mut().as_mut() {
                            st.mode = match button {
                                Button::Window => Mode::Window,
                                Button::Scroll => Mode::Scroll,
                                _ => Mode::Rectangle,
                            };
                        }
                    });
                    redraw(hwnd);
                }
                Click::Snip(snip @ Some(_)) => finish(snip),
                Click::Scroll(p) => finish_scroll(p),
                _ => redraw(hwnd),
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let snip = STATE.with(|s| {
                let mut b = s.borrow_mut();
                let st = b.as_mut()?;
                if st.mode != Mode::Rectangle {
                    return None;
                }
                st.cursor = point(lp);
                let r = selection(st)?;
                st.anchor = None;
                let snip = crop(&st.frame, r);
                if snip.is_some() {
                    // Screen coordinates, for "Repeat last region".
                    let (x, y) = (st.frame.x, st.frame.y);
                    LAST_REGION.with(|l| l.set(Some(RECT { left: r.left + x, top: r.top + y, right: r.right + x, bottom: r.bottom + y })));
                }
                Some(snip)
            });
            let _ = ReleaseCapture();
            match snip {
                Some(Some(snip)) => finish(Some(snip)),
                // Too small: stay open and ready for another drag.
                _ => redraw(hwnd),
            }
            return LRESULT(0);
        }
        WM_RBUTTONDOWN => {
            finish(None);
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            if wp.0 as u16 == VK_ESCAPE.0 {
                finish(None);
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    if st.anchor.is_some() && HWND(lp.0 as *mut _) != hwnd {
                        st.anchor = None;
                    }
                }
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            // Losing activation to another app (Alt+Tab, a notification) cancels, so the overlay never lingers.
            if (wp.0 & 0xFFFF) == WA_INACTIVE as usize {
                let still_ours = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd == hwnd).unwrap_or(false));
                if still_ours {
                    finish(None);
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::darken;

    #[test]
    fn darkening_keeps_opacity_and_lowers_each_channel() {
        assert_eq!(darken(&[200, 100, 0, 255]), vec![90, 45, 0, 255]);
    }
}
