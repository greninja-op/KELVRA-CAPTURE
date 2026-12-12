//! Shared KELVRA controls for every Capture window: buttons, chips, switches, sliders, status dots, focus rings,
//! toolbars and the hit list that turns clicks into actions. All drawn with GDI in the KELVRA tokens (`gdi.rs`);
//! no Windows default controls.
//!
//! Usage: each window keeps a `Hits<T>` (T is its own action enum), clears it at the start of a paint, draws with the
//! functions below (each pushes its rectangle), and looks clicks up with `Hits::at`.

use windows::Win32::Foundation::{COLORREF, POINT, RECT};
use windows::Win32::Graphics::Gdi::*;

use crate::gdi::{self, Dib};

pub const LEFT: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_SINGLELINE.0 | DT_VCENTER.0 | DT_END_ELLIPSIS.0 | DT_NOPREFIX.0);
pub const RIGHT: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_RIGHT.0 | DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0);
pub const CENTER: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0);
pub const WRAP: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_WORDBREAK.0 | DT_NOPREFIX.0);

pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

pub fn inside(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

pub fn point(lp: windows::Win32::Foundation::LPARAM) -> POINT {
    POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 }
}

/// Fonts at one scale. Created per window and rebuilt on DPI change.
pub struct Fonts {
    pub scale: f64,
    pub title: HFONT,
    pub body: HFONT,
    pub body_b: HFONT,
    pub small: HFONT,
    pub small_b: HFONT,
    pub mono: HFONT,
}

impl Fonts {
    pub fn new(scale: f64) -> Fonts {
        let p = |v: i32| (v as f64 * scale).round() as i32;
        Fonts {
            scale,
            title: gdi::font(p(20), 600, false),
            body: gdi::font(p(14), 400, false),
            body_b: gdi::font(p(14), 600, false),
            small: gdi::font(p(12), 400, false),
            small_b: gdi::font(p(12), 600, false),
            mono: gdi::font(p(11), 400, true),
        }
    }

    /// Design pixels to device pixels.
    pub fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [self.title, self.body, self.body_b, self.small, self.small_b, self.mono] {
            gdi::delete_font(f);
        }
    }
}

/// Clickable rectangles of one paint, last drawn on top.
pub struct Hits<T: Copy + PartialEq> {
    pub list: Vec<(RECT, T)>,
    pub hover: Option<T>,
    pub focus: Option<T>,
}

impl<T: Copy + PartialEq> Default for Hits<T> {
    fn default() -> Self {
        Hits { list: Vec::new(), hover: None, focus: None }
    }
}

impl<T: Copy + PartialEq> Hits<T> {
    pub fn clear(&mut self) {
        self.list.clear();
    }

    pub fn push(&mut self, r: RECT, t: T) {
        self.list.push((r, t));
    }

    pub fn at(&self, p: POINT) -> Option<T> {
        self.list.iter().rev().find(|(r, _)| inside(r, p)).map(|(_, t)| *t)
    }

    pub fn rect_of(&self, t: T) -> Option<RECT> {
        self.list.iter().rev().find(|(_, h)| *h == t).map(|(r, _)| *r)
    }

    /// Moves keyboard focus through the targets accepted by `focusable`, in drawing order.
    pub fn cycle(&mut self, back: bool, focusable: impl Fn(&T) -> bool) {
        let mut order: Vec<T> = Vec::new();
        for (_, t) in &self.list {
            if focusable(t) && !order.contains(t) {
                order.push(*t);
            }
        }
        if order.is_empty() {
            return;
        }
        let pos = self.focus.and_then(|f| order.iter().position(|t| *t == f));
        let next = match (pos, back) {
            (None, false) => 0,
            (None, true) => order.len() - 1,
            (Some(i), false) => (i + 1) % order.len(),
            (Some(i), true) => (i + order.len() - 1) % order.len(),
        };
        self.focus = Some(order[next]);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Coral fill: the one main action of a view.
    Primary,
    /// Raised fill.
    Secondary,
    /// No fill until hovered.
    Ghost,
}

pub fn focus_ring<T: Copy + PartialEq>(f: &Fonts, dc: HDC, hits: &Hits<T>, r: RECT, t: T, radius: i32) {
    if hits.focus == Some(t) {
        let g = f.px(3);
        gdi::rounded_border(dc, rect(r.left - g, r.top - g, r.right + g, r.bottom + g), gdi::ACCENT, f.px(2).max(2), radius + g * 2);
    }
}

pub fn button_width(f: &Fonts, dc: HDC, label: &str, kind: Kind) -> i32 {
    let font = if kind == Kind::Primary { f.body_b } else { f.body };
    gdi::measure(dc, label, font).0 + f.px(28)
}

/// A text button with its left edge at `x` (or its right edge, when `right_align`). Returns its width.
#[allow(clippy::too_many_arguments)]
pub fn button<T: Copy + PartialEq>(f: &Fonts, dc: HDC, hits: &mut Hits<T>, x: i32, y: i32, label: &str, t: T, kind: Kind, right_align: bool) -> i32 {
    button_state(f, dc, hits, x, y, label, t, kind, right_align, true)
}

/// As `button`, drawn disabled (no hit) when `enabled` is false.
#[allow(clippy::too_many_arguments)]
pub fn button_state<T: Copy + PartialEq>(f: &Fonts, dc: HDC, hits: &mut Hits<T>, x: i32, y: i32, label: &str, t: T, kind: Kind, right_align: bool, enabled: bool) -> i32 {
    let font = if kind == Kind::Primary { f.body_b } else { f.body };
    let w = button_width(f, dc, label, kind);
    let h = f.px(36);
    let left = if right_align { x - w } else { x };
    let r = rect(left, y, left + w, y + h);
    let hovered = enabled && hits.hover == Some(t);
    let radius = f.px(8);
    let (fill, color) = match kind {
        Kind::Primary => (if hovered { gdi::ACCENT_HOVER } else { gdi::ACCENT }, gdi::BG_PANEL),
        Kind::Secondary => (if hovered { gdi::BG_HOVER } else { gdi::BG_ELEVATED }, gdi::TEXT),
        Kind::Ghost => (gdi::BG_HOVER, if hovered { gdi::TEXT } else { gdi::TEXT_2 }),
    };
    let color = if enabled { color } else { gdi::TEXT_3 };
    if kind != Kind::Ghost || hovered {
        let fill = if enabled { fill } else { gdi::BG_SIDEBAR };
        gdi::rounded(dc, r, fill, fill, radius);
    }
    gdi::text(dc, label, r, color, font, CENTER);
    if enabled {
        focus_ring(f, dc, hits, r, t, radius);
        hits.push(r, t);
    }
    w
}

/// A pill showing one choice of a set. Returns its width.
#[allow(clippy::too_many_arguments)]
pub fn chip<T: Copy + PartialEq>(f: &Fonts, dc: HDC, hits: &mut Hits<T>, x: i32, y: i32, label: &str, t: T, on: bool) -> i32 {
    let font = if on { f.small_b } else { f.small };
    let w = gdi::measure(dc, label, font).0 + f.px(24);
    let r = rect(x, y, x + w, y + f.px(30));
    let fill = if on { gdi::BG_ACTIVE } else if hits.hover == Some(t) { gdi::BG_HOVER } else { gdi::BG_SIDEBAR };
    gdi::rounded(dc, r, fill, if on { gdi::ACCENT } else { fill }, r.bottom - r.top);
    gdi::text(dc, label, r, if on { gdi::TEXT } else { gdi::TEXT_2 }, font, CENTER);
    focus_ring(f, dc, hits, r, t, r.bottom - r.top);
    hits.push(r, t);
    w
}

/// An on/off switch drawn with its right edge at `right`, centred on `cy`. The caller pushes the hit (usually the
/// whole row).
pub fn switch(f: &Fonts, dc: HDC, right: i32, cy: i32, on: bool) {
    let (w, h) = (f.px(36), f.px(20));
    let track = rect(right - w, cy - h / 2, right, cy + h / 2);
    let color = if on { gdi::ACCENT } else { gdi::BG_ACTIVE };
    gdi::rounded(dc, track, color, color, h);
    let k = h - f.px(6);
    let kx = if on { track.right - f.px(3) - k } else { track.left + f.px(3) };
    let knob = rect(kx, track.top + f.px(3), kx + k, track.top + f.px(3) + k);
    let kc = if on { gdi::BG_PANEL } else { gdi::TEXT_2 };
    gdi::rounded(dc, knob, kc, kc, k);
}

/// A horizontal slider track with a value in 0..=1 and an optional range highlight (for trims). Returns the track
/// rectangle; the caller pushes the hit and maps clicks with `slider_value`.
pub fn slider(f: &Fonts, dc: HDC, r: RECT, value: f64, range: Option<(f64, f64)>) -> RECT {
    let cy = (r.top + r.bottom) / 2;
    let h = f.px(4);
    let track = rect(r.left, cy - h / 2, r.right, cy + h / 2);
    gdi::rounded(dc, track, gdi::BG_ACTIVE, gdi::BG_ACTIVE, h);
    let w = (r.right - r.left) as f64;
    if let Some((a, b)) = range {
        let (a, b) = (a.clamp(0.0, 1.0), b.clamp(0.0, 1.0));
        let sel = rect(r.left + (w * a) as i32, track.top, r.left + (w * b) as i32, track.bottom);
        gdi::rounded(dc, sel, gdi::BORDER, gdi::BORDER, h);
    }
    let fillr = rect(r.left, track.top, r.left + (w * value.clamp(0.0, 1.0)) as i32, track.bottom);
    gdi::rounded(dc, fillr, gdi::ACCENT, gdi::ACCENT, h);
    let k = f.px(14);
    let kx = r.left + (w * value.clamp(0.0, 1.0)) as i32;
    gdi::rounded(dc, rect(kx - k / 2, cy - k / 2, kx + k / 2, cy + k / 2), gdi::TEXT, gdi::TEXT, k);
    r
}

pub fn slider_value(r: RECT, x: i32) -> f64 {
    let w = (r.right - r.left).max(1) as f64;
    ((x - r.left) as f64 / w).clamp(0.0, 1.0)
}

/// A status dot and its label. Returns the width used.
pub fn status(f: &Fonts, dc: HDC, x: i32, cy: i32, color: COLORREF, label: &str) -> i32 {
    let d = f.px(8);
    gdi::rounded(dc, rect(x, cy - d / 2, x + d, cy + d / 2), color, color, d);
    let (tw, _) = gdi::measure(dc, label, f.small);
    gdi::text(dc, label, rect(x + d + f.px(8), cy - f.px(10), x + d + f.px(8) + tw + 2, cy + f.px(10)), gdi::TEXT_2, f.small, LEFT);
    d + f.px(8) + tw
}

/// A toolbar strip: sidebar fill with a hairline at the bottom (or top when `bottom_edge` is false).
pub fn bar(dc: HDC, r: RECT, line_at_bottom: bool) {
    gdi::fill(dc, r, gdi::BG_SIDEBAR);
    let y = if line_at_bottom { r.bottom - 1 } else { r.top };
    gdi::fill(dc, rect(r.left, y, r.right, y + 1), gdi::LINE);
}

/// A short notice at the bottom centre of `area`.
pub fn toast(f: &Fonts, dc: HDC, area: RECT, msg: &str) {
    let max_w = (area.right - area.left - f.px(64)).min(f.px(720));
    let (tw, _) = gdi::measure(dc, msg, f.body);
    let w = (tw + f.px(40)).min(max_w);
    let h = f.px(40);
    let cx = (area.left + area.right) / 2;
    let r = rect(cx - w / 2, area.bottom - f.px(24) - h, cx + w / 2, area.bottom - f.px(24));
    gdi::rounded(dc, r, gdi::BG_ELEVATED, gdi::BORDER, f.px(8));
    gdi::text(dc, msg, rect(r.left + f.px(20), r.top, r.right - f.px(20), r.bottom), gdi::TEXT, f.body, LEFT);
}

/// Where an image of `w` x `h` sits inside `area`, centred. `enlarge` allows scaling up.
pub fn fit(area: RECT, w: i32, h: i32, enlarge: bool) -> RECT {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    if w <= 0 || h <= 0 || aw <= 0 || ah <= 0 {
        return rect(area.left, area.top, area.left, area.top);
    }
    let mut s = (aw as f64 / w as f64).min(ah as f64 / h as f64);
    if !enlarge {
        s = s.min(1.0);
    }
    let (tw, th) = ((w as f64 * s).round() as i32, (h as f64 * s).round() as i32);
    let left = area.left + (aw - tw) / 2;
    let top = area.top + (ah - th) / 2;
    rect(left, top, left + tw, top + th)
}

/// Copies `src` (a part of `dib`) to `dest`, stretching with halftone when the sizes differ.
pub fn blit(dc: HDC, dib: &Dib, dest: RECT, src: RECT) {
    let (dw, dh) = (dest.right - dest.left, dest.bottom - dest.top);
    let (sw, sh) = (src.right - src.left, src.bottom - src.top);
    if dw <= 0 || dh <= 0 || sw <= 0 || sh <= 0 {
        return;
    }
    unsafe {
        if dw == sw && dh == sh {
            let _ = BitBlt(dc, dest.left, dest.top, dw, dh, Some(dib.dc), src.left, src.top, SRCCOPY);
        } else {
            SetStretchBltMode(dc, HALFTONE);
            let _ = SetBrushOrgEx(dc, 0, 0, None);
            let _ = StretchBlt(dc, dest.left, dest.top, dw, dh, Some(dib.dc), src.left, src.top, sw, sh, SRCCOPY);
        }
    }
}

/// Dims everything in `area` with the panel colour, for dialogs drawn on top.
pub fn dim(dc: HDC, area: RECT, alpha: u8) {
    if let Some(d) = Dib::new(1, 1) {
        unsafe {
            *d.bits = 0x18;
            *d.bits.add(1) = 0x19;
            *d.bits.add(2) = 0x1A;
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: 0 };
            let _ = AlphaBlend(dc, area.left, area.top, area.right - area.left, area.bottom - area.top, d.dc, 0, 0, 1, 1, blend);
        }
    }
}

/// Applies the dark title bar in the sidebar colour (Windows 11; older versions keep their own).
pub fn dark_title_bar(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE};
    unsafe {
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        let caption = gdi::BG_SIDEBAR.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
        let text = gdi::TEXT.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, &text as *const _ as *const _, 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum H {
        A,
        B,
        C,
    }

    #[test]
    fn the_top_hit_wins_and_focus_cycles_in_drawing_order() {
        let mut h: Hits<H> = Hits::default();
        h.push(rect(0, 0, 100, 100), H::A);
        h.push(rect(10, 10, 20, 20), H::B);
        h.push(rect(200, 0, 210, 10), H::C);
        assert_eq!(h.at(POINT { x: 15, y: 15 }), Some(H::B));
        assert_eq!(h.at(POINT { x: 50, y: 50 }), Some(H::A));
        h.cycle(false, |t| *t != H::A);
        assert_eq!(h.focus, Some(H::B));
        h.cycle(false, |t| *t != H::A);
        assert_eq!(h.focus, Some(H::C));
        h.cycle(false, |t| *t != H::A);
        assert_eq!(h.focus, Some(H::B));
        h.cycle(true, |t| *t != H::A);
        assert_eq!(h.focus, Some(H::C));
    }

    #[test]
    fn sliders_map_clicks_to_values() {
        let r = rect(100, 0, 300, 20);
        assert_eq!(slider_value(r, 100), 0.0);
        assert_eq!(slider_value(r, 200), 0.5);
        assert_eq!(slider_value(r, 999), 1.0);
    }
}
