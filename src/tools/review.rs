//! Review of a scrolling capture before it is saved: the stitched page at fit width with vertical scrolling, the
//! rows where screenfuls were joined marked with thin dashed lines (so a bad join is easy to spot), and top and
//! bottom trim handles to cut off a header, a cookie banner or the end of the page. Save posts the trimmed capture to
//! the host as `WM_APP_SNIP_DONE`; Cancel and Esc discard it.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::overlay::Snip;
use crate::ui::{self, Fonts, Hits, Kind};

/// The fewest rows a trim may leave.
const MIN_ROWS: u32 = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Seams,
    Cancel,
    Save,
    Top,
    Bottom,
    Thumb,
}

impl Hit {
    fn focusable(&self) -> bool {
        matches!(self, Hit::Seams | Hit::Cancel | Hit::Save)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Handle {
    Top,
    Bottom,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    Handle(Handle),
    /// Scrollbar thumb: the pointer's y and the scroll position when the drag started.
    Thumb(i32, i32),
}

/// The seams that remain after trimming to rows `top..bottom`, in rows of the trimmed image. A seam on the cut
/// itself is no longer a join and is dropped.
pub(super) fn trimmed_seams(seams: &[u32], top: u32, bottom: u32) -> Vec<u32> {
    seams.iter().filter(|&&s| s > top && s < bottom).map(|&s| s - top).collect()
}

/// New trims after dragging `handle` to image row `row`, keeping at least `MIN_ROWS` (or the whole image when it is
/// shorter) between them.
pub(super) fn drag_trim(handle: Handle, row: i64, top: u32, bottom: u32, height: u32) -> (u32, u32) {
    let min = MIN_ROWS.min(height);
    let row = row.clamp(0, height as i64) as u32;
    match handle {
        Handle::Top => (row.min(bottom.saturating_sub(min)), bottom),
        Handle::Bottom => (top, row.max(top + min).min(height)),
    }
}

/// Rows `top..bottom` of a BGRA image `width` pixels wide.
pub(super) fn trim_rows(bgra: &[u8], width: u32, top: u32, bottom: u32) -> Vec<u8> {
    let row = width as usize * 4;
    let (a, b) = (top as usize * row, (bottom as usize * row).min(bgra.len()));
    if a >= b {
        return Vec::new();
    }
    bgra[a..b].to_vec()
}

/// The on-screen scale of an image `width` pixels wide shown in `area_w` pixels: fit width, never enlarged.
pub(super) fn fit_scale(width: u32, area_w: i32) -> f64 {
    if width == 0 || area_w <= 0 {
        return 1.0;
    }
    (area_w as f64 / width as f64).min(1.0)
}

/// The status line: joins left after trimming and the size that will be saved.
pub(super) fn status_text(joins: usize, width: u32, rows: u32) -> String {
    let joins = match joins {
        0 => "No joins".to_string(),
        1 => "1 join".to_string(),
        n => format!("{n} joins"),
    };
    format!("{joins}, {width} \u{00D7} {rows} px")
}

struct State {
    hwnd: HWND,
    host: HWND,
    scale: f64,
    fonts: Fonts,
    hits: Hits<Hit>,
    image: Dib,
    seams: Vec<u32>,
    show_seams: bool,
    top: u32,
    bottom: u32,
    scroll: i32,
    /// Where the last paint put the viewport and the whole image (the image may reach far outside the window).
    view: RECT,
    img: RECT,
    shown: f64,
    content_h: i32,
    track: RECT,
    thumb: RECT,
    drag: Option<Drag>,
    /// A press on a toolbar control, fired on release over the same control.
    press: Option<Hit>,
    tracking: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

impl State {
    fn new(hwnd: HWND, host: HWND, scale: f64, image: Dib, seams: Vec<u32>) -> State {
        let h = image.height.max(0) as u32;
        let mut seams: Vec<u32> = seams.into_iter().filter(|&s| s > 0 && s < h).collect();
        seams.sort_unstable();
        seams.dedup();
        State {
            hwnd,
            host,
            scale,
            fonts: Fonts::new(scale),
            hits: Hits::default(),
            image,
            seams,
            show_seams: true,
            top: 0,
            bottom: h,
            scroll: 0,
            view: RECT::default(),
            img: RECT::default(),
            shown: 1.0,
            content_h: 0,
            track: RECT::default(),
            thumb: RECT::default(),
            drag: None,
            press: None,
            tracking: false,
        }
    }

    fn height(&self) -> u32 {
        self.image.height.max(0) as u32
    }

    fn max_scroll(&self) -> i32 {
        (self.content_h - (self.view.bottom - self.view.top)).max(0)
    }

    fn scroll_by(&mut self, d: i32) {
        self.scroll = (self.scroll + d).clamp(0, self.max_scroll());
    }

    /// The image row under screen row `y`.
    fn row_at(&self, y: i32) -> i64 {
        ((y - self.img.top) as f64 / self.shown).round() as i64
    }

    fn y_of(&self, row: u32) -> i32 {
        self.img.top + (row as f64 * self.shown).round() as i32
    }

    /// The capture as it will be saved.
    fn trimmed(&self) -> Snip {
        let w = self.image.width.max(0) as u32;
        Snip { bgra: trim_rows(super::dib_pixels(&self.image), w, self.top, self.bottom), width: w, height: self.bottom - self.top, alpha: false }
    }
}

/// Shows the stitched scrolling capture `snip` for review, with `seams` (image rows where screenfuls were joined).
/// Save posts the trimmed capture to `host` as `WM_APP_SNIP_DONE`; Cancel posts nothing. If the review window
/// cannot open, the capture is posted unchanged so it is not lost.
pub fn review_scroll(host: HWND, snip: Snip, seams: Vec<u32>) {
    if snip.width == 0 || snip.height == 0 {
        return;
    }
    let Some(image) = Dib::from_bgra(&snip.bgra, snip.width as i32, snip.height as i32) else {
        crate::notify("The capture is too large to review", "It was saved as captured.");
        super::post_snip(host, Some(snip));
        return;
    };
    let (w, h) = (snip.width, snip.height);
    drop(snip);
    if let Err((e, image)) = open(host, image, seams) {
        crate::notify("The review could not open", &format!("{e} The capture was saved as captured."));
        let bgra = super::dib_pixels(&image).to_vec();
        super::post_snip(host, Some(Snip { bgra, width: w, height: h, alpha: false }));
    }
}

fn open(host: HWND, image: Dib, seams: Vec<u32>) -> Result<(), (String, Dib)> {
    // A second review replaces the first, which is discarded as if cancelled.
    if let Some(old) = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd)) {
        unsafe {
            let _ = DestroyWindow(old);
        }
    }
    unsafe {
        let instance = match GetModuleHandleW(None) {
            Ok(i) => i,
            Err(e) => return Err((e.to_string(), image)),
        };
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("KelvraCaptureScrollReview"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("KelvraCaptureScrollReview"),
            w!("Review scrolling capture"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            900,
            800,
            None,
            None,
            Some(instance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => return Err((format!("Windows refused the window: {e}."), image)),
        };
        ui::dark_title_bar(hwnd);
        let scale = super::window_scale(hwnd);
        let work = super::work_area_at_cursor();
        let want_w = image.width + (96.0 * scale) as i32;
        let ww = want_w.clamp((640.0 * scale) as i32, (work.right - work.left) * 7 / 10).min(work.right - work.left);
        let wh = (work.bottom - work.top) * 88 / 100;
        let _ = SetWindowPos(hwnd, None, work.left + (work.right - work.left - ww) / 2, work.top + (work.bottom - work.top - wh) / 2, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
        STATE.with(|s| *s.borrow_mut() = Some(State::new(hwnd, host, scale, image, seams)));
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------------------------

fn handle(st: &State, dc: HDC, y: i32) {
    let f = &st.fonts;
    let line = f.px(2).max(2);
    gdi::fill(dc, ui::rect(st.img.left, y - line / 2, st.img.right, y - line / 2 + line), gdi::TEXT);
    let (hw, hh) = (f.px(44), f.px(14));
    let cx = (st.img.left + st.img.right) / 2;
    let pill = ui::rect(cx - hw / 2, y - hh / 2, cx + hw / 2, y + hh / 2);
    gdi::rounded(dc, pill, gdi::TEXT, gdi::TEXT, hh);
    for gy in [y - f.px(2), y + f.px(1)] {
        gdi::fill(dc, ui::rect(cx - f.px(10), gy, cx + f.px(10), gy + 1), gdi::BG_ELEVATED);
    }
}

fn paint(st: &mut State, dc: HDC, client: RECT) {
    gdi::fill(dc, client, gdi::BG_CANVAS);
    st.hits.clear();
    let bar_h = st.fonts.px(56);
    let pad = st.fonts.px(24);
    let bar_w = st.fonts.px(8);
    let width = st.image.width.max(0) as u32;
    let height = st.height();

    // The page, at fit width, scrolled.
    st.view = ui::rect(client.left, client.top + bar_h, client.right, client.bottom);
    let avail = (st.view.right - st.view.left) - pad * 2 - bar_w * 2;
    st.shown = fit_scale(width, avail);
    let (iw, ih) = ((width as f64 * st.shown).round() as i32, (height as f64 * st.shown).round() as i32);
    st.content_h = ih + pad * 2;
    st.scroll = st.scroll.clamp(0, st.max_scroll());
    let left = st.view.left + ((st.view.right - st.view.left) - iw) / 2;
    st.img = ui::rect(left, st.view.top + pad - st.scroll, left + iw, st.view.top + pad - st.scroll + ih);

    // Only the visible rows are stretched.
    let vis_top = st.img.top.max(st.view.top);
    let vis_bottom = st.img.bottom.min(st.view.bottom);
    if vis_bottom > vis_top && st.shown > 0.0 {
        let src_top = (((vis_top - st.img.top) as f64 / st.shown).floor() as i32).clamp(0, height as i32);
        let src_bottom = (((vis_bottom - st.img.top) as f64 / st.shown).ceil() as i32).clamp(src_top, height as i32);
        let dest = ui::rect(st.img.left, st.y_of(src_top as u32), st.img.right, st.y_of(src_bottom as u32));
        ui::blit(dc, &st.image, dest, ui::rect(0, src_top, width as i32, src_bottom));
    }

    // Trimmed-away parts, dimmed.
    let (yt, yb) = (st.y_of(st.top), st.y_of(st.bottom));
    if st.top > 0 {
        ui::dim(dc, ui::rect(st.img.left, st.img.top.max(st.view.top), st.img.right, yt.min(st.view.bottom)), 200);
    }
    if st.bottom < height {
        ui::dim(dc, ui::rect(st.img.left, yb.max(st.view.top), st.img.right, st.img.bottom.min(st.view.bottom)), 200);
    }

    if st.show_seams {
        let f = &st.fonts;
        for &s in &st.seams {
            let y = st.y_of(s);
            if y >= st.view.top && y < st.view.bottom {
                super::dashed_h(dc, st.img.left, st.img.right, y, f.px(1).max(1), f.px(6), f.px(4), gdi::ACCENT);
            }
        }
    }

    handle(st, dc, yt);
    handle(st, dc, yb);
    let grab = st.fonts.px(8);
    st.hits.push(ui::rect(st.img.left, yt - grab, st.img.right, yt + grab), Hit::Top);
    st.hits.push(ui::rect(st.img.left, yb - grab, st.img.right, yb + grab), Hit::Bottom);

    // Scrollbar, only when the page is taller than the view.
    let vh = st.view.bottom - st.view.top;
    if st.content_h > vh {
        let f = &st.fonts;
        st.track = ui::rect(st.view.right - bar_w - f.px(4), st.view.top + f.px(4), st.view.right - f.px(4), st.view.bottom - f.px(4));
        let th = st.track.bottom - st.track.top;
        let thumb_h = ((th as i64 * vh as i64 / st.content_h as i64) as i32).max(f.px(32)).min(th);
        let travel = th - thumb_h;
        let y = st.track.top + if st.max_scroll() > 0 { (travel as i64 * st.scroll as i64 / st.max_scroll() as i64) as i32 } else { 0 };
        st.thumb = ui::rect(st.track.left, y, st.track.right, y + thumb_h);
        let color = if st.hits.hover == Some(Hit::Thumb) || matches!(st.drag, Some(Drag::Thumb(..))) { gdi::TEXT_3 } else { gdi::BG_ACTIVE };
        gdi::rounded(dc, st.thumb, color, color, bar_w);
        st.hits.push(st.thumb, Hit::Thumb);
    } else {
        st.track = RECT::default();
        st.thumb = RECT::default();
    }

    // Toolbar last, over the page.
    let f = &st.fonts;
    ui::bar(dc, ui::rect(client.left, client.top, client.right, client.top + bar_h), true);
    let cy = client.top + (bar_h - f.px(30)) / 2;
    let x = client.left + f.px(16);
    let cw = ui::chip(f, dc, &mut st.hits, x, cy, "Show seams", Hit::Seams, st.show_seams);
    let joins = trimmed_seams(&st.seams, st.top, st.bottom).len();
    let status = status_text(joins, width, st.bottom - st.top);
    gdi::text(dc, &status, ui::rect(x + cw + f.px(16), client.top, client.right - f.px(240), client.top + bar_h), gdi::TEXT_2, f.small, ui::LEFT);
    let by = client.top + (bar_h - f.px(36)) / 2;
    let right = client.right - f.px(16);
    let sw = ui::button(f, dc, &mut st.hits, right, by, "Save", Hit::Save, Kind::Primary, true);
    ui::button(f, dc, &mut st.hits, right - sw - f.px(8), by, "Cancel", Hit::Cancel, Kind::Secondary, true);
}

fn paint_buffered(st: &mut State, dc: HDC, client: RECT) {
    let (w, h) = (client.right - client.left, client.bottom - client.top);
    let Some(back) = Dib::new(w.max(1), h.max(1)) else { return };
    paint(st, back.dc, ui::rect(0, 0, w, h));
    unsafe {
        let _ = BitBlt(dc, 0, 0, w, h, Some(back.dc), 0, 0, SRCCOPY);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Actions and input
// ---------------------------------------------------------------------------------------------------------------

fn redraw(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn save(hwnd: HWND) {
    let result = with_state(|st| (st.host, st.trimmed()));
    if let Some((host, snip)) = result {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        super::post_snip(host, Some(snip));
    }
}

fn activate(hwnd: HWND, hit: Hit) {
    match hit {
        Hit::Seams => {
            with_state(|st| st.show_seams = !st.show_seams);
            redraw(hwnd);
        }
        Hit::Cancel => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        Hit::Save => save(hwnd),
        Hit::Top | Hit::Bottom | Hit::Thumb => {}
    }
}

fn key(hwnd: HWND, vk: VIRTUAL_KEY) {
    let shift = unsafe { (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 };
    match vk {
        VK_ESCAPE => activate(hwnd, Hit::Cancel),
        VK_RETURN | VK_SPACE => {
            let target = with_state(|st| st.hits.focus).flatten().unwrap_or(Hit::Save);
            activate(hwnd, target);
        }
        VK_TAB => {
            with_state(|st| st.hits.cycle(shift, Hit::focusable));
            redraw(hwnd);
        }
        VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT | VK_HOME | VK_END => {
            with_state(|st| {
                let page = (st.view.bottom - st.view.top) * 9 / 10;
                let line = st.fonts.px(48);
                match vk {
                    VK_UP => st.scroll_by(-line),
                    VK_DOWN => st.scroll_by(line),
                    VK_PRIOR => st.scroll_by(-page),
                    VK_NEXT => st.scroll_by(page),
                    VK_HOME => st.scroll = 0,
                    _ => st.scroll = st.max_scroll(),
                }
            });
            redraw(hwnd);
        }
        _ => {}
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            with_state(|st| paint_buffered(st, dc, client));
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let p = ui::point(lp);
            with_state(|st| {
                if !st.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    st.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                match st.drag {
                    Some(Drag::Handle(h)) => {
                        // Near the top or bottom of the view, the page scrolls along.
                        let edge = st.fonts.px(32);
                        if p.y < st.view.top + edge {
                            st.scroll_by(-st.fonts.px(24));
                        } else if p.y > st.view.bottom - edge {
                            st.scroll_by(st.fonts.px(24));
                        }
                        st.img.top = st.view.top + st.fonts.px(24) - st.scroll;
                        let (t, b) = drag_trim(h, st.row_at(p.y), st.top, st.bottom, st.height());
                        st.top = t;
                        st.bottom = b;
                    }
                    Some(Drag::Thumb(y0, s0)) => {
                        let travel = (st.track.bottom - st.track.top) - (st.thumb.bottom - st.thumb.top);
                        if travel > 0 {
                            st.scroll = s0 + ((p.y - y0) as i64 * st.max_scroll() as i64 / travel as i64) as i32;
                            st.scroll_by(0);
                        }
                    }
                    None => st.hits.hover = st.hits.at(p),
                }
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        0x02A3 => {
            // WM_MOUSELEAVE
            with_state(|st| {
                st.tracking = false;
                st.hits.hover = None;
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let p = ui::point(lp);
            let _ = SetFocus(Some(hwnd));
            let pressed = with_state(|st| {
                let hit = st.hits.at(p);
                if !matches!(hit, Some(h) if h.focusable()) {
                    st.hits.focus = None;
                }
                st.drag = match hit {
                    Some(Hit::Top) => Some(Drag::Handle(Handle::Top)),
                    Some(Hit::Bottom) => Some(Drag::Handle(Handle::Bottom)),
                    Some(Hit::Thumb) => Some(Drag::Thumb(p.y, st.scroll)),
                    _ => None,
                };
                hit.filter(|h| h.focusable())
            })
            .flatten();
            let _ = SetCapture(hwnd);
            with_state(|st| st.press = pressed);
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let p = ui::point(lp);
            let fire = with_state(|st| {
                st.drag = None;
                let pressed = st.press.take()?;
                (st.hits.at(p) == Some(pressed)).then_some(pressed)
            })
            .flatten();
            let _ = ReleaseCapture();
            if let Some(hit) = fire {
                activate(hwnd, hit);
            }
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            with_state(|st| {
                let step = st.fonts.px(120);
                st.scroll_by(-delta * step / 120);
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                let over = with_state(|st| match st.drag {
                    Some(Drag::Handle(_)) => Some(Hit::Top),
                    Some(Drag::Thumb(..)) => Some(Hit::Thumb),
                    None => st.hits.hover,
                })
                .flatten();
                let cursor = match over {
                    Some(Hit::Top | Hit::Bottom) => IDC_SIZENS,
                    Some(Hit::Thumb) | None => IDC_ARROW,
                    Some(_) => IDC_HAND,
                };
                SetCursor(LoadCursorW(None, cursor).ok());
                return LRESULT(1);
            }
        }
        WM_KEYDOWN => {
            key(hwnd, VIRTUAL_KEY(wp.0 as u16));
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            with_state(|st| st.drag = None);
            return LRESULT(0);
        }
        WM_SIZE => redraw(hwnd),
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            let scale = with_state(|st| st.scale).unwrap_or(1.0);
            info.ptMinTrackSize = POINT { x: (560.0 * scale) as i32, y: (420.0 * scale) as i32 };
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let dpi = (wp.0 & 0xFFFF) as f64;
            let suggested = *(lp.0 as *const RECT);
            with_state(|st| {
                st.scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
                st.fonts = Fonts::new(st.scale);
            });
            let _ = SetWindowPos(hwnd, None, suggested.left, suggested.top, suggested.right - suggested.left, suggested.bottom - suggested.top, SWP_NOZORDER | SWP_NOACTIVATE);
            return LRESULT(0);
        }
        WM_DESTROY => {
            STATE.with(|s| {
                if let Ok(mut b) = s.try_borrow_mut() {
                    if b.as_ref().map(|st| st.hwnd == hwnd).unwrap_or(false) {
                        *b = None;
                    }
                }
            });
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
    fn seams_follow_the_trim() {
        let seams = [500, 900, 1300, 1700];
        assert_eq!(trimmed_seams(&seams, 0, 2000), vec![500, 900, 1300, 1700]);
        assert_eq!(trimmed_seams(&seams, 600, 1500), vec![300, 700]);
        // A seam exactly on a cut is gone.
        assert_eq!(trimmed_seams(&seams, 900, 1700), vec![400]);
    }

    #[test]
    fn trims_keep_order_and_a_minimum_height() {
        assert_eq!(drag_trim(Handle::Top, 300, 0, 1000, 1000), (300, 1000));
        assert_eq!(drag_trim(Handle::Top, 995, 0, 1000, 1000), (1000 - MIN_ROWS, 1000));
        assert_eq!(drag_trim(Handle::Top, -40, 100, 1000, 1000), (0, 1000));
        assert_eq!(drag_trim(Handle::Bottom, 700, 100, 1000, 1000), (100, 700));
        assert_eq!(drag_trim(Handle::Bottom, 50, 100, 1000, 1000), (100, 100 + MIN_ROWS));
        assert_eq!(drag_trim(Handle::Bottom, 5000, 100, 1000, 1000), (100, 1000));
        // A very short image cannot be trimmed below its own height.
        assert_eq!(drag_trim(Handle::Bottom, 0, 0, 10, 10), (0, 10));
    }

    #[test]
    fn trimming_copies_whole_rows() {
        let bgra: Vec<u8> = (0..6u8).flat_map(|r| [r, r, r, 255, r, r, r, 255]).collect();
        let out = trim_rows(&bgra, 2, 2, 4);
        assert_eq!(out.len(), 2 * 2 * 4);
        assert_eq!(out[0], 2);
        assert_eq!(out[8], 3);
        assert!(trim_rows(&bgra, 2, 4, 4).is_empty());
        assert_eq!(fit_scale(2000, 1000), 0.5);
        assert_eq!(fit_scale(500, 1000), 1.0);
        assert_eq!(status_text(1, 1280, 9000), "1 join, 1280 \u{00D7} 9000 px");
        assert_eq!(status_text(0, 10, 20), "No joins, 10 \u{00D7} 20 px");
    }

    #[test]
    fn the_review_window_renders_and_trims_off_screen() {
        crate::gdi::load_fonts();
        let (w, h) = (900u32, 4200u32);
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let band = crate::tools::render::synthetic_frame(w, 1);
            for (i, c) in band.chunks_exact(4).enumerate() {
                let stripe = (y / 60) % 2 == 0 && i > 60 && i < 700 && (y % 60) < 14;
                px.extend_from_slice(if stripe { &[0x93, 0x9E, 0xA3, 255] } else { c });
            }
        }
        let image = Dib::from_bgra(&px, w as i32, h as i32).unwrap();
        let mut st = State::new(HWND::default(), HWND::default(), 1.0, image, vec![700, 1400, 2100, 2800, 3500]);
        let (cw, ch) = (1000, 760);
        let dib = Dib::new(cw, ch).unwrap();
        paint(&mut st, dib.dc, ui::rect(0, 0, cw, ch));
        crate::tools::render::write(&dib, "review-top");
        st.top = 120;
        st.scroll = 520;
        st.hits.focus = Some(Hit::Save);
        paint(&mut st, dib.dc, ui::rect(0, 0, cw, ch));
        crate::tools::render::write(&dib, "review-trimmed");
        st.bottom = 3900;
        st.show_seams = false;
        st.scroll = st.max_scroll();
        paint(&mut st, dib.dc, ui::rect(0, 0, cw, ch));
        crate::tools::render::write(&dib, "review-end");
        let snip = st.trimmed();
        assert_eq!((snip.width, snip.height, snip.alpha), (w, 3780, false));
        assert_eq!(&snip.bgra[0..4], &px[(120 * w * 4) as usize..(120 * w * 4) as usize + 4]);
        assert_eq!(trimmed_seams(&st.seams, st.top, st.bottom), vec![580, 1280, 1980, 2680, 3380]);
    }
}
