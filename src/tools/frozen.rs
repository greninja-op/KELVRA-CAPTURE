//! Tools on the frozen screen: the colour picker, the ruler and freeform (lasso) capture.
//!
//! Each takes a copy of every monitor (`screen::capture`, physical pixels) and shows it in one topmost popup covering
//! the virtual screen, the same way the snip overlay does. Esc or a right-click closes; losing activation to another
//! app closes too, so a frozen screen never lingers. Only one frozen tool is open at a time.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::overlay::Snip;
use crate::screen::Frame;
use crate::ui;

/// Which tool the frozen screen is showing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tool {
    Picker,
    Ruler,
    Freeform,
}

/// Magnifier cells on each side; odd, so one pixel sits in the centre.
const MAG_CELLS: i32 = 11;
/// Design pixels per magnified screen pixel.
const MAG_ZOOM: i32 = 10;

struct State {
    hwnd: HWND,
    /// Freeform posts its result here.
    host: Option<HWND>,
    tool: Tool,
    frame: Frame,
    bright: Dib,
    /// The frame darkened, for freeform (outside the drawn shape).
    dim: Option<Dib>,
    back: Dib,
    scale: f64,
    /// Monitors in client pixels, for placing the hint and the magnifier.
    monitors: Vec<RECT>,
    /// The monitor the hint sits on: the one under the pointer when the tool opened.
    home: RECT,
    /// The pointer, in client pixels (the raw position, before any snapping).
    cursor: POINT,
    /// The picked pixel. Follows the pointer; arrow keys move it one pixel.
    pick: POINT,
    /// Ruler: where the drag started and where it is now (snapped). `None` until the first drag.
    measure: Option<(POINT, POINT)>,
    dragging: bool,
    shift: bool,
    /// Ruler: the size last copied with C, shown in the hint until the next drag.
    copied: Option<String>,
    /// Freeform: the drawn path, in client pixels.
    path: Vec<POINT>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

// ---------------------------------------------------------------------------------------------------------------
// Pure logic
// ---------------------------------------------------------------------------------------------------------------

/// `#RRGGBB` for a colour, upper case, as design tools write it.
pub(super) fn hex(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// `RGB 217, 119, 87`.
pub(super) fn rgb_label(r: u8, g: u8, b: u8) -> String {
    format!("RGB {r}, {g}, {b}")
}

/// The colour at `p` of a BGRA frame, as (r, g, b). `None` outside the frame.
fn color_at(bgra: &[u8], width: u32, height: u32, p: POINT) -> Option<(u8, u8, u8)> {
    if p.x < 0 || p.y < 0 || p.x >= width as i32 || p.y >= height as i32 {
        return None;
    }
    let i = (p.y as usize * width as usize + p.x as usize) * 4;
    let px = bgra.get(i..i + 3)?;
    Some((px[2], px[1], px[0]))
}

/// With `straight` (Shift held), keeps only the longer axis of the drag from `a` to `b`, so the line is exactly
/// horizontal or vertical.
pub(super) fn snap(a: POINT, b: POINT, straight: bool) -> POINT {
    if !straight {
        return b;
    }
    if (b.x - a.x).abs() >= (b.y - a.y).abs() {
        POINT { x: b.x, y: a.y }
    } else {
        POINT { x: a.x, y: b.y }
    }
}

/// Width, height and diagonal of the measurement from `a` to `b`, in pixels.
pub(super) fn measure(a: POINT, b: POINT) -> (u32, u32, f64) {
    let (dx, dy) = ((b.x as i64 - a.x as i64).unsigned_abs(), (b.y as i64 - a.y as i64).unsigned_abs());
    (dx as u32, dy as u32, ((dx * dx + dy * dy) as f64).sqrt())
}

/// What C copies: `W x H`.
pub(super) fn size_text(w: u32, h: u32) -> String {
    format!("{w} x {h}")
}

/// Where a box of `size` goes next to the point `p`: below and to the right, flipped to the other side of `p` when it
/// would leave `bounds`, and kept inside `bounds`.
pub(super) fn place_beside(p: POINT, size: (i32, i32), bounds: RECT, gap: i32) -> RECT {
    let (w, h) = size;
    let mut x = p.x + gap;
    if x + w > bounds.right {
        x = p.x - gap - w;
    }
    let mut y = p.y + gap;
    if y + h > bounds.bottom {
        y = p.y - gap - h;
    }
    x = x.clamp(bounds.left, (bounds.right - w).max(bounds.left));
    y = y.clamp(bounds.top, (bounds.bottom - h).max(bounds.top));
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

/// Even-odd test: is the point (x, y) inside the closed polygon `poly`? The reference `lasso_mask` is checked
/// against.
#[cfg(test)]
pub(super) fn point_in_polygon(x: f64, y: f64, poly: &[(f64, f64)]) -> bool {
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let ((xi, yi), (xj, yj)) = (poly[i], poly[j]);
        if (yi > y) != (yj > y) {
            let cross = xi + (y - yi) * (xj - xi) / (yj - yi);
            if x < cross {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// The smallest whole-pixel box (x, y, w, h) holding every point of `poly`, cut to a `width` x `height` frame.
/// `None` when nothing of it is on the frame.
pub(super) fn bounding_box(poly: &[(f64, f64)], width: u32, height: u32) -> Option<(i32, i32, u32, u32)> {
    if poly.is_empty() {
        return None;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for &(x, y) in poly {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    let left = (x0.floor() as i64).max(0);
    let top = (y0.floor() as i64).max(0);
    let right = (x1.ceil() as i64).min(width as i64);
    let bottom = (y1.ceil() as i64).min(height as i64);
    (right > left && bottom > top).then(|| (left as i32, top as i32, (right - left) as u32, (bottom - top) as u32))
}

/// For the box (x, y, w, h), one byte per pixel: 255 where the pixel centre is inside `poly`, 0 outside. Same rule
/// as `point_in_polygon`, row by row: the edge crossings of each row are found once and sorted.
pub(super) fn lasso_mask(poly: &[(f64, f64)], x: i32, y: i32, w: u32, h: u32) -> Vec<u8> {
    let mut mask = vec![0u8; w as usize * h as usize];
    let n = poly.len();
    if n < 3 {
        return mask;
    }
    let mut cross = Vec::with_capacity(16);
    for row in 0..h as usize {
        let yc = y as f64 + row as f64 + 0.5;
        cross.clear();
        let mut j = n - 1;
        for i in 0..n {
            let ((xi, yi), (xj, yj)) = (poly[i], poly[j]);
            if (yi > yc) != (yj > yc) {
                cross.push(xi + (yc - yi) * (xj - xi) / (yj - yi));
            }
            j = i;
        }
        if cross.is_empty() {
            continue;
        }
        cross.sort_by(|a, b| a.total_cmp(b));
        let line = &mut mask[row * w as usize..(row + 1) * w as usize];
        for (col, m) in line.iter_mut().enumerate() {
            let xc = x as f64 + col as f64 + 0.5;
            // Crossings to the right of the centre; an odd count means inside.
            let right = cross.len() - cross.partition_point(|c| *c <= xc);
            if right % 2 == 1 {
                *m = 255;
            }
        }
    }
    mask
}

/// One round of Chaikin corner cutting on a closed path: a smoother outline with the same overall shape.
pub(super) fn smooth(points: &[POINT]) -> Vec<(f64, f64)> {
    let n = points.len();
    if n < 3 {
        return points.iter().map(|p| (p.x as f64, p.y as f64)).collect();
    }
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let (a, b) = (points[i], points[(i + 1) % n]);
        let (ax, ay, bx, by) = (a.x as f64, a.y as f64, b.x as f64, b.y as f64);
        out.push((0.75 * ax + 0.25 * bx, 0.75 * ay + 0.25 * by));
        out.push((0.25 * ax + 0.75 * bx, 0.25 * ay + 0.75 * by));
    }
    out
}

/// Absolute area of a closed polygon (shoelace formula).
fn area(poly: &[(f64, f64)]) -> f64 {
    let n = poly.len();
    let mut s = 0.0;
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + 1) % n]);
        s += a.0 * b.1 - b.0 * a.1;
    }
    (s / 2.0).abs()
}

/// Cuts the shape `poly` out of a BGRA frame: the bounding box, opaque inside the shape and fully transparent
/// (alpha 0, colour cleared) outside. `None` for a path too small to be meant as a capture.
pub(super) fn cut_lasso(bgra: &[u8], width: u32, height: u32, poly: &[(f64, f64)]) -> Option<Snip> {
    if poly.len() < 3 || area(poly) < 64.0 {
        return None;
    }
    let (x, y, w, h) = bounding_box(poly, width, height)?;
    if w < crate::geometry::MIN_SELECTION_PX || h < crate::geometry::MIN_SELECTION_PX {
        return None;
    }
    let mask = lasso_mask(poly, x, y, w, h);
    let mut out = vec![0u8; w as usize * h as usize * 4];
    for row in 0..h as usize {
        let src = ((y as usize + row) * width as usize + x as usize) * 4;
        let line = bgra.get(src..src + w as usize * 4)?;
        for col in 0..w as usize {
            if mask[row * w as usize + col] != 0 {
                let o = (row * w as usize + col) * 4;
                out[o..o + 3].copy_from_slice(&line[col * 4..col * 4 + 3]);
                out[o + 3] = 255;
            }
        }
    }
    Some(Snip { bgra: out, width: w, height: h, alpha: true })
}

// ---------------------------------------------------------------------------------------------------------------
// Opening and closing
// ---------------------------------------------------------------------------------------------------------------

/// Colour picker on the frozen screen: a magnifier follows the pointer with the colour under it in HEX and RGB.
/// Arrow keys move one pixel. A click or Enter copies `#RRGGBB` as text and closes. Esc closes.
pub fn color_picker() {
    if let Err(e) = open(Tool::Picker, None) {
        crate::notify("The colour picker could not open", &e);
    }
}

/// Ruler on the frozen screen: drag to measure width, height and diagonal in pixels. Shift keeps the line
/// horizontal or vertical, C copies `W x H`, and it keeps measuring until Esc.
pub fn ruler() {
    if let Err(e) = open(Tool::Ruler, None) {
        crate::notify("The ruler could not open", &e);
    }
}

/// Freeform capture: draw a closed shape on the frozen screen. On release the shape's bounding box is posted to
/// `host` as `WM_APP_SNIP_DONE` with a `Box<Option<Snip>>` (transparent outside the shape, `alpha: true`). Esc posts
/// `None`. A tiny path is ignored and the screen stays ready for another try.
pub fn freeform(host: HWND) {
    if let Err(e) = open(Tool::Freeform, Some(host)) {
        crate::notify("Freeform capture could not open", &e);
        super::post_snip(host, None);
    }
}

fn is_open() -> bool {
    STATE.with(|s| s.borrow().is_some())
}

impl State {
    /// The tool's state for a frozen `frame`, with `cursor` and `monitors` in client pixels.
    fn new(tool: Tool, host: Option<HWND>, frame: Frame, hwnd: HWND, scale: f64, cursor: POINT, monitors: Vec<RECT>) -> Result<State, String> {
        let (w, h) = (frame.width as i32, frame.height as i32);
        let memory = "Not enough memory to show the screen.";
        let bright = Dib::from_bgra(&frame.bgra, w, h).ok_or(memory)?;
        let dim = if tool == Tool::Freeform {
            let dark: Vec<u8> = frame.bgra.chunks_exact(4).flat_map(|p| [(p[0] as u16 * 45 / 100) as u8, (p[1] as u16 * 45 / 100) as u8, (p[2] as u16 * 45 / 100) as u8, 255]).collect();
            Some(Dib::from_bgra(&dark, w, h).ok_or(memory)?)
        } else {
            None
        };
        let back = Dib::new(w, h).ok_or(memory)?;
        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        let home = monitors.iter().find(|m| ui::inside(m, cursor)).or(monitors.first()).copied().unwrap_or(full);
        Ok(State {
            hwnd,
            host,
            tool,
            frame,
            bright,
            dim,
            back,
            scale,
            monitors,
            home,
            cursor,
            pick: cursor,
            measure: None,
            dragging: false,
            shift: false,
            copied: None,
            path: Vec::new(),
        })
    }

    fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }

    fn monitor_at(&self, p: POINT) -> RECT {
        self.monitors.iter().find(|m| ui::inside(m, p)).copied().unwrap_or(self.home)
    }
}

fn open(tool: Tool, host: Option<HWND>) -> Result<(), String> {
    if is_open() || crate::overlay::is_open() {
        return Ok(());
    }
    let frame = crate::screen::capture()?;
    let origin = POINT { x: frame.x, y: frame.y };
    let monitors = crate::screen::monitors()
        .into_iter()
        .map(|r| RECT { left: r.left - origin.x, top: r.top - origin.y, right: r.right - origin.x, bottom: r.bottom - origin.y })
        .collect();
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            lpszClassName: w!("KelvraCaptureFrozenTool"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("KelvraCaptureFrozenTool"),
            w!("KELVRA Capture"),
            WS_POPUP,
            frame.x,
            frame.y,
            frame.width as i32,
            frame.height as i32,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The screen could not be shown: {e}"))?;
        let cursor = POINT { x: cursor.x - origin.x, y: cursor.y - origin.y };
        let scale = super::window_scale(hwnd);
        let st = match State::new(tool, host, frame, hwnd, scale, cursor, monitors) {
            Ok(st) => st,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
        };
        STATE.with(|s| *s.borrow_mut() = Some(st));
        let _ = ShowWindow(hwnd, SW_SHOW);
        // A background app may not take the foreground directly; see overlay.rs.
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

/// Closes the tool. Freeform tells its host the capture was cancelled.
fn cancel() {
    if let Some(st) = close() {
        if let (Tool::Freeform, Some(host)) = (st.tool, st.host) {
            super::post_snip(host, None);
        }
    }
}

/// Copies the picked colour and closes.
fn pick_color() {
    let picked = STATE.with(|s| {
        let b = s.borrow();
        let st = b.as_ref()?;
        let (r, g, bl) = color_at(&st.frame.bgra, st.frame.width, st.frame.height, st.pick)?;
        Some((st.hwnd, hex(r, g, bl)))
    });
    let Some((hwnd, text)) = picked else { return };
    let copied = crate::share::copy_text(hwnd, &text);
    close();
    match copied {
        Ok(()) => crate::notify("Colour copied", &text),
        Err(e) => crate::notify("The colour could not be copied", &e),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------------------------------------------

fn hint_text(st: &State) -> String {
    match st.tool {
        Tool::Picker => "Click or press Enter to copy the colour. Arrow keys move one pixel. Esc closes.".into(),
        Tool::Ruler => match &st.copied {
            Some(size) => format!("Copied {size}. Drag to measure again. Esc closes."),
            None => "Drag to measure. Shift keeps it straight. C copies the size. Esc closes.".into(),
        },
        Tool::Freeform => "Draw around what you want to capture. Esc cancels.".into(),
    }
}

fn paint_hint(st: &State, dc: HDC) {
    let small = gdi::font(st.px(13), 400, false);
    let text = hint_text(st);
    let (tw, th) = gdi::measure(dc, &text, small);
    let pad = st.px(10);
    let cx = (st.home.left + st.home.right) / 2;
    let top = st.home.top + st.px(16);
    let r = RECT { left: cx - tw / 2 - pad, top, right: cx + tw / 2 + pad, bottom: top + th + pad * 2 };
    gdi::rounded(dc, r, gdi::BG_SIDEBAR, gdi::BORDER, st.px(10));
    gdi::text(dc, &text, r, gdi::TEXT_2, small, ui::CENTER);
    gdi::delete_font(small);
}

/// A small two-tone square around a screen pixel, visible on light and dark content.
fn marker(st: &State, dc: HDC, p: POINT) {
    let k = st.px(4).max(3);
    gdi::outline(dc, RECT { left: p.x - k - 1, top: p.y - k - 1, right: p.x + k + 2, bottom: p.y + k + 2 }, gdi::BG_PANEL, 1);
    gdi::outline(dc, RECT { left: p.x - k, top: p.y - k, right: p.x + k + 1, bottom: p.y + k + 1 }, gdi::TEXT, 1);
}

fn paint_picker(st: &State, dc: HDC) {
    marker(st, dc, st.pick);
    let cell = st.px(MAG_ZOOM).max(4);
    let mag = cell * MAG_CELLS;
    let pad = st.px(8);
    let label_h = st.px(48);
    let size = (mag + pad * 2, mag + pad * 2 + label_h);
    let panel = place_beside(st.pick, size, st.monitor_at(st.pick), st.px(24));
    gdi::rounded(dc, panel, gdi::BG_PANEL, gdi::BORDER, st.px(14));

    let m = RECT { left: panel.left + pad, top: panel.top + pad, right: panel.left + pad + mag, bottom: panel.top + pad + mag };
    unsafe {
        let radius = st.px(8);
        let rgn = CreateRoundRectRgn(m.left, m.top, m.right + 1, m.bottom + 1, radius, radius);
        SelectClipRgn(dc, Some(rgn));
        let half = MAG_CELLS / 2;
        for j in 0..MAG_CELLS {
            for i in 0..MAG_CELLS {
                let p = POINT { x: st.pick.x + i - half, y: st.pick.y + j - half };
                let color = color_at(&st.frame.bgra, st.frame.width, st.frame.height, p).map(|(r, g, b)| gdi::rgb(r, g, b)).unwrap_or(gdi::BG_PANEL);
                let x = m.left + i * cell;
                let y = m.top + j * cell;
                gdi::fill(dc, RECT { left: x, top: y, right: x + cell, bottom: y + cell }, color);
            }
        }
        // The pixel grid.
        for k in 1..MAG_CELLS {
            gdi::fill(dc, RECT { left: m.left + k * cell, top: m.top, right: m.left + k * cell + 1, bottom: m.bottom }, gdi::LINE);
            gdi::fill(dc, RECT { left: m.left, top: m.top + k * cell, right: m.right, bottom: m.top + k * cell + 1 }, gdi::LINE);
        }
        SelectClipRgn(dc, None);
        let _ = DeleteObject(HGDIOBJ(rgn.0));
    }
    // The centre pixel, outlined light inside dark so it shows on any colour.
    let c = RECT { left: m.left + (MAG_CELLS / 2) * cell, top: m.top + (MAG_CELLS / 2) * cell, right: m.left + (MAG_CELLS / 2 + 1) * cell + 1, bottom: m.top + (MAG_CELLS / 2 + 1) * cell + 1 };
    gdi::outline(dc, RECT { left: c.left - 1, top: c.top - 1, right: c.right + 1, bottom: c.bottom + 1 }, gdi::BG_PANEL, 1);
    gdi::outline(dc, c, gdi::TEXT, st.px(2).max(2));

    if let Some((r, g, b)) = color_at(&st.frame.bgra, st.frame.width, st.frame.height, st.pick) {
        let big = gdi::font(st.px(15), 600, true);
        let small = gdi::font(st.px(12), 400, true);
        let top = m.bottom + st.px(8);
        let sw = st.px(16);
        let swatch = RECT { left: m.left, top: top + st.px(2), right: m.left + sw, bottom: top + st.px(2) + sw };
        gdi::rounded(dc, swatch, gdi::rgb(r, g, b), gdi::BORDER, st.px(4));
        let tx = swatch.right + st.px(8);
        gdi::text(dc, &hex(r, g, b), RECT { left: tx, top, right: m.right, bottom: top + st.px(20) }, gdi::TEXT, big, ui::LEFT);
        gdi::text(dc, &rgb_label(r, g, b), RECT { left: m.left, top: top + st.px(22), right: m.right, bottom: top + st.px(40) }, gdi::TEXT_2, small, ui::LEFT);
        gdi::delete_font(big);
        gdi::delete_font(small);
    }
}

fn paint_ruler(st: &State, dc: HDC) {
    let (w, h) = (st.frame.width as i32, st.frame.height as i32);
    let thick = st.px(1).max(1);
    let (dash, gap) = (st.px(6), st.px(4));
    let Some((a, b)) = st.measure else {
        // A crosshair through the pointer until the first drag.
        super::dashed_h(dc, 0, w, st.cursor.y, thick, dash, gap, gdi::ACCENT);
        super::dashed_v(dc, st.cursor.x, 0, h, thick, dash, gap, gdi::ACCENT);
        return;
    };
    // Guides through both ends, across the whole screen.
    for y in [a.y, b.y] {
        super::dashed_h(dc, 0, w, y, thick, dash, gap, gdi::ACCENT);
    }
    for x in [a.x, b.x] {
        super::dashed_v(dc, x, 0, h, thick, dash, gap, gdi::ACCENT);
    }
    super::line(dc, a, b, st.px(2).max(1), gdi::ACCENT);
    marker(st, dc, a);
    marker(st, dc, b);

    let (mw, mh, diag) = measure(a, b);
    let big = gdi::font(st.px(14), 600, true);
    let small = gdi::font(st.px(12), 400, true);
    let first = format!("{mw} \u{00D7} {mh} px");
    let second = format!("Diagonal {diag:.1} px");
    let (w1, h1) = gdi::measure(dc, &first, big);
    let (w2, h2) = gdi::measure(dc, &second, small);
    let pad = st.px(10);
    let size = (w1.max(w2) + pad * 2, h1 + h2 + st.px(4) + pad * 2);
    let tag = place_beside(b, size, st.monitor_at(b), st.px(16));
    gdi::rounded(dc, tag, gdi::BG_PANEL, gdi::BORDER, st.px(10));
    gdi::text(dc, &first, RECT { left: tag.left + pad, top: tag.top + pad, right: tag.right, bottom: tag.top + pad + h1 }, gdi::TEXT, big, ui::LEFT);
    gdi::text(dc, &second, RECT { left: tag.left + pad, top: tag.top + pad + h1 + st.px(4), right: tag.right, bottom: tag.bottom }, gdi::TEXT_2, small, ui::LEFT);
    gdi::delete_font(big);
    gdi::delete_font(small);
}

fn paint_freeform(st: &State, dc: HDC) {
    if st.path.len() < 2 {
        return;
    }
    unsafe {
        if st.path.len() >= 3 {
            let rgn = CreatePolygonRgn(&st.path, ALTERNATE);
            if !rgn.is_invalid() {
                SelectClipRgn(dc, Some(rgn));
                let _ = BitBlt(dc, 0, 0, st.frame.width as i32, st.frame.height as i32, Some(st.bright.dc), 0, 0, SRCCOPY);
                SelectClipRgn(dc, None);
                let _ = DeleteObject(HGDIOBJ(rgn.0));
            }
        }
        let pen = CreatePen(PS_SOLID, st.px(2).max(1), gdi::ACCENT);
        let old = SelectObject(dc, HGDIOBJ(pen.0));
        let mut closed = st.path.clone();
        closed.push(st.path[0]);
        let _ = Polyline(dc, &closed);
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

fn paint(st: &State, dc: HDC) {
    let (w, h) = (st.frame.width as i32, st.frame.height as i32);
    let back = st.back.dc;
    unsafe {
        let base = st.dim.as_ref().unwrap_or(&st.bright);
        let _ = BitBlt(back, 0, 0, w, h, Some(base.dc), 0, 0, SRCCOPY);
    }
    match st.tool {
        Tool::Picker => paint_picker(st, back),
        Tool::Ruler => paint_ruler(st, back),
        Tool::Freeform => paint_freeform(st, back),
    }
    if !st.dragging {
        paint_hint(st, back);
    }
    unsafe {
        let _ = BitBlt(dc, 0, 0, w, h, Some(back), 0, 0, SRCCOPY);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------------------------------------------

fn redraw(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

/// What a mouse release or key asks for once the state borrow has ended.
enum After {
    Nothing,
    Redraw,
    Cancel,
    PickColor,
    CopySize(HWND, String),
    Snip(HWND, Snip),
}

fn release(p: POINT) -> After {
    with_state(|st| {
        if !st.dragging {
            return After::Nothing;
        }
        st.dragging = false;
        match st.tool {
            Tool::Ruler => {
                if let Some((a, _)) = st.measure {
                    let b = snap(a, p, st.shift);
                    st.measure = if a.x == b.x && a.y == b.y { None } else { Some((a, b)) };
                }
                After::Redraw
            }
            Tool::Freeform => {
                st.path.push(p);
                let poly = smooth(&st.path);
                match (cut_lasso(&st.frame.bgra, st.frame.width, st.frame.height, &poly), st.host) {
                    (Some(snip), Some(host)) => After::Snip(host, snip),
                    _ => {
                        // Too small to be meant: stay open for another try.
                        st.path.clear();
                        After::Redraw
                    }
                }
            }
            Tool::Picker => After::Nothing,
        }
    })
    .unwrap_or(After::Nothing)
}

fn run_after(hwnd: HWND, after: After) {
    match after {
        After::Nothing => {}
        After::Redraw => redraw(hwnd),
        After::Cancel => cancel(),
        After::PickColor => pick_color(),
        After::CopySize(owner, text) => {
            let result = crate::share::copy_text(owner, &text);
            with_state(|st| st.copied = Some(result.map(|_| text).unwrap_or_else(|e| e)));
            redraw(hwnd);
        }
        After::Snip(host, snip) => {
            close();
            super::post_snip(host, Some(snip));
        }
    }
}

fn key(vk: VIRTUAL_KEY, down: bool) -> After {
    with_state(|st| {
        if vk == VK_SHIFT {
            st.shift = down;
            if let (Tool::Ruler, true, Some((a, _))) = (st.tool, st.dragging, st.measure) {
                st.measure = Some((a, snap(a, st.cursor, st.shift)));
            }
            return After::Redraw;
        }
        if !down {
            return After::Nothing;
        }
        if vk == VK_ESCAPE {
            return After::Cancel;
        }
        match st.tool {
            Tool::Picker => {
                let (dx, dy) = match vk {
                    VK_LEFT => (-1, 0),
                    VK_RIGHT => (1, 0),
                    VK_UP => (0, -1),
                    VK_DOWN => (0, 1),
                    VK_RETURN | VK_SPACE => return After::PickColor,
                    _ => return After::Nothing,
                };
                st.pick.x = (st.pick.x + dx).clamp(0, st.frame.width as i32 - 1);
                st.pick.y = (st.pick.y + dy).clamp(0, st.frame.height as i32 - 1);
                After::Redraw
            }
            Tool::Ruler if vk == VK_C => match st.measure {
                Some((a, b)) => {
                    let (w, h, _) = measure(a, b);
                    After::CopySize(st.hwnd, size_text(w, h))
                }
                None => After::Nothing,
            },
            _ => After::Nothing,
        }
    })
    .unwrap_or(After::Nothing)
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
            SetCursor(LoadCursorW(None, IDC_CROSS).ok());
            return LRESULT(1);
        }
        WM_MOUSEMOVE => {
            let p = ui::point(lp);
            let shift = (wp.0 & 0x0004) != 0;
            with_state(|st| {
                st.cursor = p;
                st.shift = shift;
                match st.tool {
                    Tool::Picker => st.pick = p,
                    Tool::Ruler => {
                        if let (true, Some((a, _))) = (st.dragging, st.measure) {
                            st.measure = Some((a, snap(a, p, shift)));
                        }
                    }
                    Tool::Freeform => {
                        if st.dragging {
                            let min = st.px(2).max(2);
                            let far = st.path.last().map(|q| (q.x - p.x).abs() >= min || (q.y - p.y).abs() >= min).unwrap_or(true);
                            if far {
                                st.path.push(p);
                            }
                        }
                    }
                }
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let p = ui::point(lp);
            let after = with_state(|st| {
                st.cursor = p;
                match st.tool {
                    Tool::Picker => {
                        st.pick = p;
                        After::PickColor
                    }
                    Tool::Ruler => {
                        st.measure = Some((p, p));
                        st.dragging = true;
                        st.copied = None;
                        let _ = SetCapture(hwnd);
                        After::Redraw
                    }
                    Tool::Freeform => {
                        st.path = vec![p];
                        st.dragging = true;
                        let _ = SetCapture(hwnd);
                        After::Redraw
                    }
                }
            })
            .unwrap_or(After::Nothing);
            run_after(hwnd, after);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let after = release(ui::point(lp));
            let _ = ReleaseCapture();
            run_after(hwnd, after);
            return LRESULT(0);
        }
        WM_RBUTTONDOWN => {
            cancel();
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_KEYUP => {
            let after = key(VIRTUAL_KEY(wp.0 as u16), msg == WM_KEYDOWN);
            run_after(hwnd, after);
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            // Capture taken away mid-drag (another window grabbed the mouse): drop the half-drawn path.
            if HWND(lp.0 as *mut _) != hwnd {
                with_state(|st| {
                    if st.dragging {
                        st.dragging = false;
                        st.path.clear();
                    }
                });
                redraw(hwnd);
            }
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            if (wp.0 & 0xFFFF) == WA_INACTIVE as usize {
                let ours = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd == hwnd).unwrap_or(false));
                if ours {
                    cancel();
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
    use super::*;

    fn p(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn colours_format_as_hex_and_rgb() {
        assert_eq!(hex(0xD9, 0x77, 0x57), "#D97757");
        assert_eq!(hex(0, 10, 255), "#000AFF");
        assert_eq!(rgb_label(217, 119, 87), "RGB 217, 119, 87");
        let bgra = [0x57u8, 0x77, 0xD9, 255, 1, 2, 3, 255];
        assert_eq!(color_at(&bgra, 2, 1, p(0, 0)), Some((0xD9, 0x77, 0x57)));
        assert_eq!(color_at(&bgra, 2, 1, p(1, 0)), Some((3, 2, 1)));
        assert_eq!(color_at(&bgra, 2, 1, p(2, 0)), None);
        assert_eq!(color_at(&bgra, 2, 1, p(-1, 0)), None);
    }

    #[test]
    fn ruler_measures_in_any_direction() {
        let (w, h, d) = measure(p(100, 100), p(400, 500));
        assert_eq!((w, h), (300, 400));
        assert!((d - 500.0).abs() < 1e-9);
        assert_eq!(measure(p(400, 500), p(100, 100)).0, 300);
        assert_eq!(measure(p(-50, 0), p(50, 0)), (100, 0, 100.0));
        assert_eq!(size_text(300, 400), "300 x 400");
    }

    #[test]
    fn shift_snaps_to_the_longer_axis() {
        let a = p(100, 100);
        assert_eq!(snap(a, p(300, 130), true), p(300, 100));
        assert_eq!(snap(a, p(120, 20), true), p(100, 20));
        assert_eq!(snap(a, p(300, 130), false), p(300, 130));
        // A perfect diagonal keeps the horizontal.
        assert_eq!(snap(a, p(150, 150), true), p(150, 100));
    }

    #[test]
    fn boxes_beside_the_pointer_flip_at_the_edges() {
        let screen = RECT { left: 0, top: 0, right: 1000, bottom: 800 };
        assert_eq!(place_beside(p(100, 100), (200, 100), screen, 20), RECT { left: 120, top: 120, right: 320, bottom: 220 });
        // Near the right and bottom edges it goes left and above.
        assert_eq!(place_beside(p(950, 780), (200, 100), screen, 20), RECT { left: 730, top: 660, right: 930, bottom: 760 });
        // Never outside the monitor.
        let r = place_beside(p(5, 5), (2000, 50), screen, 20);
        assert_eq!(r.left, 0);
    }

    #[test]
    fn point_in_polygon_handles_concave_shapes() {
        // A U shape: the notch in the middle is outside.
        let u = [(0.0, 0.0), (30.0, 0.0), (30.0, 30.0), (20.0, 30.0), (20.0, 10.0), (10.0, 10.0), (10.0, 30.0), (0.0, 30.0)];
        assert!(point_in_polygon(5.0, 20.0, &u));
        assert!(point_in_polygon(25.0, 20.0, &u));
        assert!(point_in_polygon(15.0, 5.0, &u));
        assert!(!point_in_polygon(15.0, 20.0, &u));
        assert!(!point_in_polygon(35.0, 5.0, &u));
        assert!(!point_in_polygon(5.0, 5.0, &u[..2]));
    }

    #[test]
    fn the_mask_matches_the_point_test_pixel_for_pixel() {
        let star: Vec<(f64, f64)> = (0..10)
            .map(|i| {
                let a = i as f64 * std::f64::consts::PI / 5.0;
                let r = if i % 2 == 0 { 40.0 } else { 15.0 };
                (50.3 + r * a.cos(), 47.7 + r * a.sin())
            })
            .collect();
        let (x, y, w, h) = bounding_box(&star, 200, 200).unwrap();
        let mask = lasso_mask(&star, x, y, w, h);
        let mut inside = 0;
        for row in 0..h as i32 {
            for col in 0..w as i32 {
                let want = point_in_polygon(x as f64 + col as f64 + 0.5, y as f64 + row as f64 + 0.5, &star);
                assert_eq!(mask[(row * w as i32 + col) as usize] == 255, want, "pixel {col},{row}");
                inside += want as u32;
            }
        }
        assert!(inside > 500);
    }

    #[test]
    fn the_bounding_box_covers_the_path_and_stays_on_the_frame() {
        let path = [(10.2, 20.7), (50.0, 5.5), (30.9, 60.1)];
        assert_eq!(bounding_box(&path, 100, 100), Some((10, 5, 40, 56)));
        let spill = [(-20.0, -5.0), (40.0, 10.0), (90.0, 130.0)];
        assert_eq!(bounding_box(&spill, 64, 100), Some((0, 0, 64, 100)));
        assert_eq!(bounding_box(&[(200.0, 200.0), (300.0, 250.0)], 100, 100), None);
    }

    #[test]
    fn a_lasso_cut_is_transparent_outside_the_shape() {
        let (w, h) = (40u32, 30u32);
        let frame: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, 7, 9, 255]).collect();
        // A triangle with its corners at pixel centres.
        let tri = [(5.0, 5.0), (35.0, 5.0), (5.0, 25.0)];
        let snip = cut_lasso(&frame, w, h, &tri).unwrap();
        assert_eq!((snip.width, snip.height, snip.alpha), (30, 20, true));
        let at = |x: usize, y: usize| &snip.bgra[(y * 30 + x) * 4..(y * 30 + x) * 4 + 4];
        // Near the right-angle corner: inside, original colour.
        let src = ((6 * w + 6) * 4) as usize;
        assert_eq!(at(1, 1), &frame[src..src + 4]);
        // The far corner of the box is outside the triangle.
        assert_eq!(at(29, 19), &[0, 0, 0, 0]);
        // Tiny paths are ignored.
        assert!(cut_lasso(&frame, w, h, &[(1.0, 1.0), (4.0, 1.0), (1.0, 4.0)]).is_none());
        assert!(cut_lasso(&frame, w, h, &[(1.0, 1.0), (30.0, 1.0)]).is_none());
    }

    #[test]
    fn smoothing_keeps_the_shape_closed_and_inside_its_corners() {
        let square = [p(0, 0), p(100, 0), p(100, 100), p(0, 100)];
        let s = smooth(&square);
        assert_eq!(s.len(), 8);
        assert_eq!(s[0], (25.0, 0.0));
        assert_eq!(s[7], (0.0, 25.0));
        let (x, y, w, h) = bounding_box(&s, 1000, 1000).unwrap();
        assert_eq!((x, y, w, h), (0, 0, 100, 100));
    }

    fn state(tool: Tool, scale: f64) -> State {
        let (w, h) = (1280u32, 800u32);
        let frame = Frame { x: 0, y: 0, width: w, height: h, bgra: crate::tools::render::synthetic_frame(w, h) };
        let mon = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        State::new(tool, None, frame, HWND::default(), scale, p(600, 300), vec![mon]).unwrap()
    }

    fn render(st: &State, name: &str) {
        let dib = Dib::new(st.frame.width as i32, st.frame.height as i32).unwrap();
        paint(st, dib.dc);
        crate::tools::render::write(&dib, name);
    }

    #[test]
    fn frozen_tools_render_off_screen() {
        crate::gdi::load_fonts();
        let mut st = state(Tool::Picker, 1.0);
        st.pick = p(812, 205);
        render(&st, "picker");
        st.pick = p(1270, 790);
        render(&st, "picker-corner");

        let mut st = state(Tool::Ruler, 1.0);
        render(&st, "ruler-idle");
        st.measure = Some((p(200, 150), p(620, 410)));
        render(&st, "ruler");
        st.copied = Some(size_text(420, 260));
        st.measure = Some((p(200, 150), snap(p(200, 150), p(700, 180), true)));
        render(&st, "ruler-snapped-copied");

        let mut st = state(Tool::Freeform, 1.25);
        st.path = (0..60)
            .map(|i| {
                let a = i as f64 * std::f64::consts::TAU / 60.0;
                let r = 180.0 + 40.0 * (3.0 * a).sin();
                p((560.0 + r * a.cos()) as i32, (420.0 + r * 0.8 * a.sin()) as i32)
            })
            .collect();
        render(&st, "freeform");
        let poly = smooth(&st.path);
        let snip = cut_lasso(&st.frame.bgra, st.frame.width, st.frame.height, &poly).unwrap();
        if let Some(dir) = std::env::var_os("KC_RENDER_DIR") {
            let png = crate::save::encode_png_alpha(&snip.bgra, snip.width, snip.height, true).unwrap();
            std::fs::write(std::path::Path::new(&dir).join("freeform-result.png"), png).unwrap();
        }
    }
}
