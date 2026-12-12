//! The comparison window: two captures side by side, or one over the other with a wipe divider. Both are aligned at
//! the top left and scaled to the same width (the wider of the two, so neither loses detail). Save comparison writes
//! the current view at full resolution as a PNG next to the first capture; Annotate saves it and opens it in the
//! editor; dragging the preview out of the window hands the saved file to another app.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::ui::{self, Fonts, Hits, Kind};

/// Space between the two images in side-by-side mode, in image pixels.
pub(super) const GAP: u32 = 16;
const TIMER_TOAST: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    SideBySide,
    Wipe,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Side,
    Wipe,
    Swap,
    Annotate,
    Save,
    Preview,
    Divider,
}

impl Hit {
    fn focusable(&self) -> bool {
        !matches!(self, Hit::Preview | Hit::Divider)
    }
}

/// One capture, flattened onto the canvas colour and scaled to the shared width.
struct Side {
    name: String,
    dib: Dib,
}

/// The composite layout: the shared width, each image's height at that width, and the composite size.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Layout {
    pub width: u32,
    pub left_h: u32,
    pub right_h: u32,
    pub total_w: u32,
    pub total_h: u32,
}

/// Height of a `w` x `h` image scaled to `width`, at least one pixel.
pub(super) fn scaled_height(w: u32, h: u32, width: u32) -> u32 {
    if w == 0 {
        return 1;
    }
    ((h as f64 * width as f64 / w as f64).round() as u32).max(1)
}

/// The layout of a comparison of `left` and `right` (sizes as width, height) in `mode`.
pub(super) fn layout(mode: Mode, left: (u32, u32), right: (u32, u32)) -> Layout {
    let width = left.0.max(right.0).max(1);
    let left_h = scaled_height(left.0, left.1, width);
    let right_h = scaled_height(right.0, right.1, width);
    let total_h = left_h.max(right_h);
    let total_w = match mode {
        Mode::SideBySide => width * 2 + GAP,
        Mode::Wipe => width,
    };
    Layout { width, left_h, right_h, total_w, total_h }
}

/// The column where the wipe divider sits for a position in 0..=1.
pub(super) fn divider_column(width: u32, divider: f64) -> u32 {
    ((width as f64 * divider.clamp(0.0, 1.0)).round() as u32).min(width)
}

const CANVAS: [u8; 4] = [0x24, 0x26, 0x26, 255];
const DIVIDER: [u8; 4] = [0xEA, 0xF1, 0xF5, 255];

/// The composite image of the current view at full resolution: BGRA, width, height. `left` and `right` are BGRA at
/// the shared width `l.width` with heights `l.left_h` and `l.right_h`.
pub(super) fn compose(mode: Mode, l: Layout, left: &[u8], right: &[u8], divider: f64) -> (Vec<u8>, u32, u32) {
    let (tw, th) = (l.total_w as usize, l.total_h as usize);
    let mut out = CANVAS.repeat(tw * th);
    let row = l.width as usize * 4;
    let mut put = |src: &[u8], h: u32, x: usize, cols: std::ops::Range<usize>| {
        for y in 0..(h as usize).min(th) {
            let s = &src[y * row + cols.start * 4..y * row + cols.end * 4];
            let o = (y * tw + x + cols.start) * 4;
            out[o..o + s.len()].copy_from_slice(s);
        }
    };
    let w = l.width as usize;
    match mode {
        Mode::SideBySide => {
            put(left, l.left_h, 0, 0..w);
            put(right, l.right_h, w + GAP as usize, 0..w);
        }
        Mode::Wipe => {
            let cut = divider_column(l.width, divider) as usize;
            put(left, l.left_h, 0, 0..w);
            put(right, l.right_h, 0, cut..w);
            // A two-pixel line where the images meet.
            let x0 = cut.saturating_sub(1).min(w.saturating_sub(2));
            for y in 0..th {
                for x in x0..(x0 + 2).min(w) {
                    let o = (y * tw + x) * 4;
                    out[o..o + 4].copy_from_slice(&DIVIDER);
                }
            }
        }
    }
    (out, l.total_w, l.total_h)
}

/// BGRA with any transparency flattened onto the canvas colour, so transparent freeform captures read clearly.
fn flatten(bgra: &mut [u8]) {
    for p in bgra.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a < 255 {
            for c in 0..3 {
                p[c] = ((p[c] as u32 * a + CANVAS[c] as u32 * (255 - a)) / 255) as u8;
            }
            p[3] = 255;
        }
    }
}

/// Reads a capture, flattens it and scales it to `width`.
fn load_side(path: &Path, bgra: Vec<u8>, w: u32, h: u32, width: u32) -> Result<Side, String> {
    let mut px = bgra;
    flatten(&mut px);
    let (px, h) = if w == width {
        (px, h)
    } else {
        let img = image::RgbaImage::from_raw(w, h, px).ok_or("The capture has an unexpected size.")?;
        let nh = scaled_height(w, h, width);
        (image::imageops::resize(&img, width, nh, image::imageops::FilterType::CatmullRom).into_raw(), nh)
    };
    let dib = Dib::from_bgra(&px, width as i32, h as i32).ok_or("Not enough memory to compare these captures.")?;
    Ok(Side { name: super::file_label(path), dib })
}

struct State {
    hwnd: HWND,
    scale: f64,
    fonts: Fonts,
    hits: Hits<Hit>,
    /// The first capture as given: the comparison is saved in its folder.
    folder: PathBuf,
    a: Side,
    b: Side,
    swapped: bool,
    mode: Mode,
    divider: f64,
    /// Where the composite was last drawn, and its scale on screen.
    preview: RECT,
    shown: f64,
    press: Option<(Hit, POINT)>,
    dragging_divider: bool,
    tracking: bool,
    /// The last saved composite and the view it shows (mode, swapped, divider column).
    saved: Option<((Mode, bool, u32), PathBuf)>,
    toast: Option<String>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

impl State {
    fn sides(&self) -> (&Side, &Side) {
        if self.swapped {
            (&self.b, &self.a)
        } else {
            (&self.a, &self.b)
        }
    }

    fn layout(&self) -> Layout {
        let (l, r) = self.sides();
        layout(self.mode, (l.dib.width as u32, l.dib.height as u32), (r.dib.width as u32, r.dib.height as u32))
    }

    fn key(&self) -> (Mode, bool, u32) {
        let column = if self.mode == Mode::Wipe { divider_column(self.layout().width, self.divider) } else { 0 };
        (self.mode, self.swapped, column)
    }

    fn composite(&self) -> (Vec<u8>, u32, u32) {
        let (l, r) = self.sides();
        compose(self.mode, self.layout(), super::dib_pixels(&l.dib), super::dib_pixels(&r.dib), self.divider)
    }

    /// The saved file for the current view, saving it first when needed.
    fn ensure_saved(&mut self) -> Result<PathBuf, String> {
        let key = self.key();
        if let Some((k, path)) = &self.saved {
            if *k == key && path.exists() {
                return Ok(path.clone());
            }
        }
        let (px, w, h) = self.composite();
        let path = super::save_png(&self.folder, &px, w, h)?;
        self.saved = Some((key, path.clone()));
        Ok(path)
    }

    fn divider_from_x(&mut self, x: i32) {
        let w = (self.layout().width as f64 * self.shown).max(1.0);
        self.divider = ((x - self.preview.left) as f64 / w).clamp(0.0, 1.0);
    }
}

/// Opens a window comparing the captures at `a` and `b`. A capture that cannot be read is reported with a
/// notification.
pub fn compare(a: &Path, b: &Path) {
    if let Err(e) = open(a, b) {
        crate::notify("The captures could not be compared", &e);
    }
}

fn open(a: &Path, b: &Path) -> Result<(), String> {
    let (abgra, aw, ah, _) = crate::share::read_bgra(a)?;
    let (bbgra, bw, bh, _) = crate::share::read_bgra(b)?;
    let width = aw.max(bw).max(1);
    let a_side = load_side(a, abgra, aw, ah, width)?;
    let b_side = load_side(b, bbgra, bw, bh, width)?;
    let folder = a.parent().map(Path::to_path_buf).unwrap_or_else(crate::save::default_folder);
    // A second comparison replaces the first.
    if let Some(old) = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd)) {
        unsafe {
            let _ = DestroyWindow(old);
        }
    }
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("KelvraCaptureCompare"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let title = HSTRING::from(format!("Compare {} and {}", a_side.name, b_side.name));
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("KelvraCaptureCompare"),
            &title,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1200,
            800,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The comparison window could not open: {e}"))?;
        ui::dark_title_bar(hwnd);
        let scale = super::window_scale(hwnd);
        let work = super::work_area_at_cursor();
        let (ww, wh) = ((work.right - work.left) * 8 / 10, (work.bottom - work.top) * 85 / 100);
        let _ = SetWindowPos(hwnd, None, work.left + (work.right - work.left - ww) / 2, work.top + (work.bottom - work.top - wh) / 2, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
        STATE.with(|s| *s.borrow_mut() = Some(State::new(hwnd, scale, folder, a_side, b_side)));
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

impl State {
    fn new(hwnd: HWND, scale: f64, folder: PathBuf, a: Side, b: Side) -> State {
        State {
            hwnd,
            scale,
            fonts: Fonts::new(scale),
            hits: Hits::default(),
            folder,
            a,
            b,
            swapped: false,
            mode: Mode::SideBySide,
            divider: 0.5,
            preview: RECT::default(),
            shown: 1.0,
            press: None,
            dragging_divider: false,
            tracking: false,
            saved: None,
            toast: None,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------------------------

fn name_tag(f: &Fonts, dc: HDC, text: &str, x: i32, y: i32, right_align: bool, max_w: i32) {
    let (tw, th) = gdi::measure(dc, text, f.small);
    let pad = f.px(8);
    let w = (tw + pad * 2).min(max_w.max(f.px(40)));
    let left = if right_align { x - w } else { x };
    let r = ui::rect(left, y, left + w, y + th + f.px(8));
    gdi::rounded(dc, r, gdi::BG_PANEL, gdi::BG_PANEL, f.px(8));
    gdi::text(dc, text, ui::rect(r.left + pad, r.top, r.right - pad, r.bottom), gdi::TEXT, f.small, ui::LEFT);
}

fn paint(st: &mut State, dc: HDC, client: RECT) {
    let f = &st.fonts;
    gdi::fill(dc, client, gdi::BG_CANVAS);
    st.hits.clear();

    // Toolbar: mode chips and Swap on the left, Annotate and the one primary action on the right.
    let bar_h = f.px(56);
    ui::bar(dc, ui::rect(client.left, client.top, client.right, client.top + bar_h), true);
    let cy = client.top + (bar_h - f.px(30)) / 2;
    let mut x = client.left + f.px(16);
    x += ui::chip(f, dc, &mut st.hits, x, cy, "Side by side", Hit::Side, st.mode == Mode::SideBySide) + f.px(6);
    x += ui::chip(f, dc, &mut st.hits, x, cy, "Wipe", Hit::Wipe, st.mode == Mode::Wipe) + f.px(16);
    let by = client.top + (bar_h - f.px(36)) / 2;
    ui::button(f, dc, &mut st.hits, x, by, "Swap", Hit::Swap, Kind::Ghost, false);
    let right = client.right - f.px(16);
    let ws = ui::button(f, dc, &mut st.hits, right, by, "Save comparison", Hit::Save, Kind::Primary, true);
    ui::button(f, dc, &mut st.hits, right - ws - f.px(8), by, "Annotate", Hit::Annotate, Kind::Secondary, true);

    // The composite, fitted into the space below.
    let l = st.layout();
    let pad = f.px(24);
    let area = ui::rect(client.left + pad, client.top + bar_h + pad, client.right - pad, client.bottom - pad);
    let fit = ui::fit(area, l.total_w as i32, l.total_h as i32, false);
    let s = if l.total_w > 0 { (fit.right - fit.left) as f64 / l.total_w as f64 } else { 1.0 };
    st.preview = fit;
    st.shown = s;
    let sx = |v: u32| (v as f64 * s).round() as i32;
    let (left, right_side) = st.sides();
    let w = sx(l.width);
    let left_r = ui::rect(fit.left, fit.top, fit.left + w, fit.top + sx(l.left_h));
    ui::blit(dc, &left.dib, left_r, ui::rect(0, 0, left.dib.width, left.dib.height));
    let tag_y = fit.top + f.px(8);
    match st.mode {
        Mode::SideBySide => {
            let rx = fit.left + sx(l.width + GAP);
            let right_r = ui::rect(rx, fit.top, rx + w, fit.top + sx(l.right_h));
            ui::blit(dc, &right_side.dib, right_r, ui::rect(0, 0, right_side.dib.width, right_side.dib.height));
            name_tag(f, dc, &left.name, left_r.left + f.px(8), tag_y, false, w - f.px(16));
            name_tag(f, dc, &right_side.name, right_r.left + f.px(8), tag_y, false, w - f.px(16));
        }
        Mode::Wipe => {
            let cut = divider_column(l.width, st.divider) as i32;
            let cx = fit.left + (cut as f64 * s).round() as i32;
            let dest = ui::rect(cx, fit.top, fit.left + w, fit.top + sx(l.right_h));
            ui::blit(dc, &right_side.dib, dest, ui::rect(cut, 0, right_side.dib.width, right_side.dib.height));
            let line = f.px(2).max(2);
            gdi::fill(dc, ui::rect(cx - line / 2, fit.top, cx - line / 2 + line, fit.bottom), gdi::TEXT);
            // The handle: a pill on the divider with two grip lines.
            let (hw, hh) = (f.px(20), f.px(44));
            let my = (fit.top + fit.bottom) / 2;
            let handle = ui::rect(cx - hw / 2, my - hh / 2, cx + hw / 2, my + hh / 2);
            gdi::rounded(dc, handle, gdi::TEXT, gdi::TEXT, hw);
            for gx in [cx - f.px(3), cx + f.px(2)] {
                gdi::fill(dc, ui::rect(gx, my - f.px(8), gx + 1.max(f.px(1)), my + f.px(8)), gdi::BG_ELEVATED);
            }
            name_tag(f, dc, &left.name, fit.left + f.px(8), tag_y, false, (cx - fit.left) - f.px(16));
            name_tag(f, dc, &right_side.name, fit.left + w - f.px(8), tag_y, true, (fit.left + w - cx) - f.px(16));
            st.hits.push(fit, Hit::Preview);
            let grab = f.px(10);
            st.hits.push(ui::rect(cx - grab, fit.top, cx + grab, fit.bottom), Hit::Divider);
        }
    }
    if st.mode == Mode::SideBySide {
        st.hits.push(fit, Hit::Preview);
    }
    if let Some(msg) = &st.toast {
        ui::toast(f, dc, client, msg);
    }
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

fn toast(hwnd: HWND, msg: impl Into<String>) {
    with_state(|st| st.toast = Some(msg.into()));
    unsafe {
        SetTimer(Some(hwnd), TIMER_TOAST, 3200, None);
    }
    redraw(hwnd);
}

fn activate(hwnd: HWND, hit: Hit) {
    match hit {
        Hit::Side | Hit::Wipe => {
            with_state(|st| st.mode = if hit == Hit::Side { Mode::SideBySide } else { Mode::Wipe });
            redraw(hwnd);
        }
        Hit::Swap => {
            with_state(|st| st.swapped = !st.swapped);
            redraw(hwnd);
        }
        Hit::Save => match with_state(|st| st.ensure_saved()) {
            Some(Ok(_)) => toast(hwnd, "Comparison saved next to the first capture"),
            Some(Err(e)) => toast(hwnd, e),
            None => {}
        },
        Hit::Annotate => match with_state(|st| st.ensure_saved()) {
            Some(Ok(path)) => {
                let _ = crate::editor::open(&path);
            }
            Some(Err(e)) => toast(hwnd, e),
            None => {}
        },
        Hit::Preview | Hit::Divider => {}
    }
}

/// Saves the current view if needed, then drags the file out as File Explorer would.
fn drag_out(hwnd: HWND) {
    match with_state(|st| st.ensure_saved()) {
        Some(Ok(path)) => {
            unsafe {
                let _ = ReleaseCapture();
            }
            if let Err(e) = crate::share::drag(hwnd, &[path]) {
                toast(hwnd, e);
            }
        }
        Some(Err(e)) => toast(hwnd, e),
        None => {}
    }
}

fn key(hwnd: HWND, vk: VIRTUAL_KEY) {
    let shift = unsafe { (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 };
    match vk {
        VK_ESCAPE => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        VK_TAB => {
            with_state(|st| st.hits.cycle(shift, Hit::focusable));
            redraw(hwnd);
        }
        VK_RETURN | VK_SPACE => {
            let target = with_state(|st| st.hits.focus).flatten().unwrap_or(Hit::Save);
            activate(hwnd, target);
        }
        VK_LEFT | VK_RIGHT => {
            with_state(|st| {
                if st.mode == Mode::Wipe {
                    let step = if shift { 0.1 } else { 0.01 };
                    st.divider = (st.divider + if vk == VK_LEFT { -step } else { step }).clamp(0.0, 1.0);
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
            let start_drag = with_state(|st| {
                if !st.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    st.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                if st.dragging_divider {
                    st.divider_from_x(p.x);
                    return false;
                }
                st.hits.hover = st.hits.at(p);
                if let Some((Hit::Preview, origin)) = st.press {
                    let (dx, dy) = (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG));
                    if (p.x - origin.x).abs() > dx || (p.y - origin.y).abs() > dy {
                        st.press = None;
                        return true;
                    }
                }
                false
            })
            .unwrap_or(false);
            redraw(hwnd);
            if start_drag {
                drag_out(hwnd);
            }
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
            with_state(|st| {
                let hit = st.hits.at(p);
                if !matches!(hit, Some(h) if h.focusable()) {
                    st.hits.focus = None;
                }
                if hit == Some(Hit::Divider) {
                    st.dragging_divider = true;
                    st.divider_from_x(p.x);
                } else {
                    st.press = hit.map(|h| (h, p));
                }
            });
            let _ = SetCapture(hwnd);
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let p = ui::point(lp);
            let fire = with_state(|st| {
                st.dragging_divider = false;
                let (pressed, _) = st.press.take()?;
                if pressed == Hit::Preview {
                    // A click on the wipe preview moves the divider there.
                    if st.mode == Mode::Wipe {
                        st.divider_from_x(p.x);
                    }
                    return None;
                }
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
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                let cursor = match with_state(|st| if st.dragging_divider { Some(Hit::Divider) } else { st.hits.hover }).flatten() {
                    Some(Hit::Divider) => IDC_SIZEWE,
                    Some(Hit::Preview) => IDC_SIZEALL,
                    Some(_) => IDC_HAND,
                    None => IDC_ARROW,
                };
                SetCursor(LoadCursorW(None, cursor).ok());
                return LRESULT(1);
            }
        }
        WM_KEYDOWN => {
            key(hwnd, VIRTUAL_KEY(wp.0 as u16));
            return LRESULT(0);
        }
        WM_TIMER => {
            if wp.0 == TIMER_TOAST {
                let _ = KillTimer(Some(hwnd), TIMER_TOAST);
                with_state(|st| st.toast = None);
                redraw(hwnd);
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            with_state(|st| st.dragging_divider = false);
            return LRESULT(0);
        }
        WM_SIZE => {
            redraw(hwnd);
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            let scale = with_state(|st| st.scale).unwrap_or(1.0);
            info.ptMinTrackSize = POINT { x: (720.0 * scale) as i32, y: (480.0 * scale) as i32 };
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
            let _ = KillTimer(Some(hwnd), TIMER_TOAST);
            STATE.with(|s| {
                let mut b = s.borrow_mut();
                if b.as_ref().map(|st| st.hwnd == hwnd).unwrap_or(false) {
                    *b = None;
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
    fn both_images_take_the_wider_width() {
        let l = layout(Mode::SideBySide, (800, 600), (1600, 900));
        assert_eq!(l, Layout { width: 1600, left_h: 1200, right_h: 900, total_w: 3216, total_h: 1200 });
        let l = layout(Mode::Wipe, (800, 600), (1600, 900));
        assert_eq!((l.total_w, l.total_h), (1600, 1200));
        assert_eq!(scaled_height(3, 1, 2), 1);
        assert_eq!(scaled_height(0, 10, 2), 1);
    }

    #[test]
    fn the_composite_places_each_image_and_the_divider() {
        let l = layout(Mode::SideBySide, (2, 2), (2, 1));
        let left = [1u8, 1, 1, 255].repeat(4);
        let right = [2u8, 2, 2, 255].repeat(2);
        let (px, w, h) = compose(Mode::SideBySide, l, &left, &right, 0.5);
        assert_eq!((w, h), (2 * 2 + GAP, 2));
        assert_eq!(&px[0..4], &[1, 1, 1, 255]);
        let rx = (2 + GAP as usize) * 4;
        assert_eq!(&px[rx..rx + 4], &[2, 2, 2, 255]);
        // Below the shorter right image: canvas.
        let below = (w as usize + 2 + GAP as usize) * 4;
        assert_eq!(&px[below..below + 4], &CANVAS);

        let l = layout(Mode::Wipe, (10, 1), (10, 1));
        let left = [1u8, 1, 1, 255].repeat(10);
        let right = [2u8, 2, 2, 255].repeat(10);
        let (px, w, _) = compose(Mode::Wipe, l, &left, &right, 0.5);
        assert_eq!(w, 10);
        let at = |x: usize| px[x * 4];
        assert_eq!((at(0), at(3), at(4), at(5), at(6), at(9)), (1, 1, DIVIDER[0], DIVIDER[0], 2, 2));
        assert_eq!(divider_column(10, 2.0), 10);
    }

    #[test]
    fn transparent_pixels_flatten_onto_the_canvas() {
        let mut px = [200u8, 100, 50, 0, 10, 20, 30, 255];
        flatten(&mut px);
        assert_eq!(px, [CANVAS[0], CANVAS[1], CANVAS[2], 255, 10, 20, 30, 255]);
    }

    fn side(name: &str, w: u32, h: u32, width: u32) -> Side {
        let px = crate::tools::render::synthetic_frame(w, h);
        load_side(Path::new(name), px, w, h, width).unwrap()
    }

    #[test]
    fn the_compare_window_renders_off_screen() {
        crate::gdi::load_fonts();
        let a = side("KELVRA Capture 2026-12-12 101500.png", 900, 600, 1200);
        let b = side("KELVRA Capture 2026-12-12 101642.png", 1200, 700, 1200);
        let mut st = State::new(HWND::default(), 1.0, PathBuf::from("."), a, b);
        let (w, h) = (1200, 760);
        let dib = Dib::new(w, h).unwrap();
        paint(&mut st, dib.dc, ui::rect(0, 0, w, h));
        crate::tools::render::write(&dib, "compare-side");
        st.mode = Mode::Wipe;
        st.divider = 0.4;
        st.hits.focus = Some(Hit::Save);
        st.toast = Some("Comparison saved next to the first capture".into());
        paint(&mut st, dib.dc, ui::rect(0, 0, w, h));
        crate::tools::render::write(&dib, "compare-wipe");
        let (px, cw, ch) = st.composite();
        assert_eq!((cw, ch), (1200, 800));
        if std::env::var_os("KC_RENDER_DIR").is_some() {
            let out = Dib::from_bgra(&px, cw as i32, ch as i32).unwrap();
            crate::tools::render::write(&out, "compare-composite-wipe");
        }
    }
}
