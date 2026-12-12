//! Scrolling capture: a long screenshot of a page that is taller than the screen.
//!
//! The page is scrolled to the top, then down step by step with the mouse wheel. After each step the visible area is
//! copied and matched against the previous copy; only the newly revealed rows are added. Rows that stay in place
//! (a fixed header or footer) are detected and kept once. The pointer rests on the scrollbar, so no link or button
//! under it changes while capturing, and the scrollbar column is left out of the result.
//!
//! It runs on its own thread: the main thread must keep answering the keyboard hook while keys and wheel turns are sent.
//! Esc stops it and keeps what was captured so far.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::overlay::Snip;

const MAX_STEPS: usize = 80;
const MAX_HEIGHT: usize = 32_000;

/// Copies a screen rectangle, BGRA, top row first.
pub fn grab(r: RECT) -> Option<Vec<u8>> {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, HGDIOBJ(bmp.0));
        let ok = BitBlt(mem, 0, 0, w, h, Some(screen), r.left, r.top, SRCCOPY).is_ok();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; w as usize * h as usize * 4];
        let rows = GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        if !ok || rows != h {
            return None;
        }
        for p in px.chunks_exact_mut(4) {
            p[3] = 255;
        }
        Some(px)
    }
}

fn row_hash(row: &[u8]) -> u64 {
    // FNV-1a.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in row {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Rows are also hashed in this many side-by-side segments, so a small fixed element (a help button, a chat badge)
/// spoils one or two segments of a row rather than the whole row.
const SEGMENTS: usize = 8;
/// Segments of a row that must agree for the row to count as the same row.
const SEGMENTS_NEEDED: usize = 6;

/// One captured screenful, cropped, with a whole-row hash and per-segment hashes for each row.
struct Shot {
    px: Vec<u8>,
    hashes: Vec<u64>,
    segments: Vec<[u64; SEGMENTS]>,
}

fn shot(px: Vec<u8>, width: usize) -> Shot {
    let row = width * 4;
    let hashes = px.chunks_exact(row).map(row_hash).collect();
    let segments = px
        .chunks_exact(row)
        .map(|r| {
            let mut out = [0u64; SEGMENTS];
            for (i, slot) in out.iter_mut().enumerate() {
                let a = (width * i / SEGMENTS) * 4;
                let b = (width * (i + 1) / SEGMENTS) * 4;
                *slot = row_hash(&r[a..b.max(a)]);
            }
            out
        })
        .collect();
    Shot { px, hashes, segments }
}

fn rows_match(a: &[u64; SEGMENTS], b: &[u64; SEGMENTS]) -> bool {
    a.iter().zip(b).filter(|(x, y)| x == y).count() >= SEGMENTS_NEEDED
}

/// How far the page moved between two screenfuls, in rows: the band of `next`, moved up by d, lines up with the band
/// of `prev`. Rows are compared whole. A few rows may differ, because a fixed button or badge in a corner stays put
/// while the page moves under it; so the best match needs 85 percent of the overlapping rows equal, not all of them.
/// Evidence is the number of different matching rows: a page of identical white rows matches at any distance, so it
/// counts as one row, not many.
fn scroll_distance(prev: &Shot, next: &Shot, t: usize, band: usize) -> Option<usize> {
    let min_overlap = (band / 8).max(8);
    let mut best: Option<(usize, f64, usize)> = None;
    for d in 1..band.saturating_sub(min_overlap) {
        let overlap = band - d;
        let mut equal = 0;
        let mut seen = std::collections::HashSet::new();
        for k in 0..overlap {
            if rows_match(&next.segments[t + k], &prev.segments[t + d + k]) {
                equal += 1;
                seen.insert(next.hashes[t + k]);
            }
        }
        let detail = seen.len();
        let ratio = equal as f64 / overlap as f64;
        if ratio < 0.85 || detail < 8.min(overlap / 2).max(2) {
            continue;
        }
        let better = match best {
            None => true,
            Some((_, r, det)) => ratio > r + 1e-9 || ((ratio - r).abs() <= 1e-9 && detail > det),
        };
        if better {
            best = Some((d, ratio, detail));
        }
    }
    best.map(|(d, _, _)| d)
}

/// Joins screenfuls into one tall image.
pub struct Stitcher {
    width: usize,
    height: usize,
    body: Vec<u8>,
    footer: Vec<u8>,
    last: Option<Shot>,
    /// Rows at the top and bottom that do not move with the page (fixed header and footer), found on the first scroll.
    fixed: Option<(usize, usize)>,
    /// Rows of the body where a newly revealed band was joined on, in order.
    seams: Vec<usize>,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Added(usize),
    /// The page did not move: the end of the page.
    End,
    /// The new screenful could not be matched (an animation or video changed it). What was joined so far is kept.
    Lost,
}

impl Stitcher {
    pub fn new(width: usize, height: usize) -> Stitcher {
        Stitcher { width, height, body: Vec::new(), footer: Vec::new(), last: None, fixed: None, seams: Vec::new() }
    }

    /// The rows of the finished image where pieces were joined: one per added band, plus the top of a fixed footer
    /// (it is taken from the first screenful and joined at the very end). Positions are final image rows.
    pub fn seams(&self) -> Vec<usize> {
        let mut out = self.seams.clone();
        if !self.footer.is_empty() {
            out.push(self.body.len() / (self.width * 4));
        }
        out
    }

    pub fn rows(&self) -> usize {
        (self.body.len() + self.footer.len()) / (self.width * 4)
    }

    pub fn add(&mut self, px: Vec<u8>) -> Step {
        let next = shot(px, self.width);
        let Some(prev) = self.last.take() else {
            self.body = next.px.clone();
            self.last = Some(next);
            return Step::Added(self.height);
        };
        let h = self.height;
        let row = self.width * 4;
        let top = (0..h).take_while(|&i| prev.hashes[i] == next.hashes[i]).count();
        if top == h {
            self.last = Some(prev);
            return Step::End;
        }
        let bottom = (0..h - top).take_while(|&i| prev.hashes[h - 1 - i] == next.hashes[h - 1 - i]).count();
        let (t, b) = *self.fixed.get_or_insert((top, bottom));
        let band = h.saturating_sub(t + b);
        if band < 2 {
            self.last = Some(prev);
            return Step::Lost;
        }
        let Some(d) = scroll_distance(&prev, &next, t, band) else {
            self.last = Some(prev);
            return Step::Lost;
        };
        if self.footer.is_empty() && b > 0 {
            // First scroll: the bottom rows of the first shot are a fixed footer. Keep them for the very end.
            let cut = self.body.len() - b * row;
            self.footer = self.body.split_off(cut);
        }
        let start = (h - b - d) * row;
        let end = (h - b) * row;
        self.seams.push(self.body.len() / row);
        self.body.extend_from_slice(&next.px[start..end]);
        self.last = Some(next);
        Step::Added(d)
    }

    pub fn finish(mut self) -> (Vec<u8>, usize, usize) {
        if self.body.is_empty() {
            return (Vec::new(), self.width, 0);
        }
        self.body.extend_from_slice(&self.footer);
        let rows = self.body.len() / (self.width * 4);
        (self.body, self.width, rows)
    }
}

fn wheel(notches: i32) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: (notches * WHEEL_DELTA as i32) as u32, dwFlags: MOUSEEVENTF_WHEEL, time: 0, dwExtraInfo: 0 },
        },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn esc_pressed() -> bool {
    unsafe { (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0 }
}

/// After a wheel turn: waits for the page to start moving (it differs from `before`), then for two copies in a row to
/// be identical (smooth scrolling has finished). A page that never moves within `limit` is returned as it is.
fn settle(r: RECT, before: Option<&[u8]>, limit: Duration) -> Option<Vec<u8>> {
    let started = Instant::now();
    let mut prev = grab(r)?;
    if let Some(before) = before {
        while prev.as_slice() == before && started.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(40));
            prev = grab(r)?;
        }
        if prev.as_slice() == before {
            return Some(prev);
        }
    }
    loop {
        std::thread::sleep(Duration::from_millis(90));
        let now = grab(r)?;
        if now == prev || started.elapsed() > limit * 2 {
            return Some(now);
        }
        prev = now;
    }
}

/// Captures the full height of the page in `area` of `window`. `scale` is the display scale (1.25 at 125 percent).
#[allow(dead_code)]
pub fn run(window: HWND, area: RECT, scale: f64) -> Result<Snip, String> {
    run_with_seams(window, area, scale).map(|(snip, _)| snip)
}

/// As `run`, and also returns the rows of the image where screenfuls were joined (see `Stitcher::seams`), so the
/// result can be reviewed before it is saved.
pub fn run_with_seams(window: HWND, area: RECT, scale: f64) -> Result<(Snip, Vec<u32>), String> {
    let mut saved = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut saved);
        crate::hook::nudge_foreground();
        let _ = SetForegroundWindow(window);
    }
    // The scrollbar column moves on every step, so it is not part of the image.
    let bar = (17.0 * scale).round() as i32;
    let content = RECT { right: area.right - bar, ..area };
    let (w, h) = ((content.right - content.left) as usize, (content.bottom - content.top) as usize);
    if w < 16 || h < 16 {
        return Err("That window is too small for a scrolling capture.".into());
    }
    // The pointer rests on the scrollbar: wheel turns scroll the page, and nothing on the page is hovered.
    unsafe {
        let _ = SetCursorPos(area.right - (bar / 2).max(2), (area.top + area.bottom) / 2);
    }
    std::thread::sleep(Duration::from_millis(150));

    // To the top first.
    let mut before = grab(content);
    for _ in 0..30 {
        wheel(25);
        let after = settle(content, before.as_deref(), Duration::from_millis(500));
        if after == before || esc_pressed() {
            break;
        }
        before = after;
    }

    let step = ((h as f64 * 0.6) / (100.0 * scale)).floor().max(1.0) as i32;
    let mut stitch = Stitcher::new(w, h);
    let mut ended_by = "end of page";
    let first = settle(content, None, Duration::from_millis(600)).ok_or("The screen could not be copied.")?;
    let mut last = first.clone();
    stitch.add(first);
    for _ in 0..MAX_STEPS {
        if esc_pressed() {
            ended_by = "Esc";
            break;
        }
        if stitch.rows() >= MAX_HEIGHT {
            ended_by = "size limit";
            break;
        }
        wheel(-step);
        let Some(px) = settle(content, Some(&last), Duration::from_millis(800)) else { break };
        last = px.clone();
        match stitch.add(px) {
            Step::Added(_) => {}
            Step::End => break,
            Step::Lost => {
                ended_by = "page changed while scrolling";
                break;
            }
        }
    }
    unsafe {
        let _ = SetCursorPos(saved.x, saved.y);
    }
    let seams = stitch.seams().into_iter().map(|s| s as u32).collect();
    let (bgra, width, height) = stitch.finish();
    if ended_by != "end of page" {
        crate::notify_later(format!("Scrolling capture stopped ({ended_by}). The part captured so far was saved."));
    }
    Ok((Snip { bgra, width: width as u32, height: height as u32, alpha: false }, seams))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page of `rows` rows, `width` pixels wide, where each row has its own colour, so every row is distinct.
    fn page(rows: usize, width: usize) -> Vec<u8> {
        (0..rows).flat_map(|r| std::iter::repeat([r as u8, (r >> 8) as u8, (r * 7) as u8, 255]).take(width).flatten()).collect()
    }

    fn view(page: &[u8], width: usize, top: usize, height: usize) -> Vec<u8> {
        page[top * width * 4..(top + height) * width * 4].to_vec()
    }

    #[test]
    fn screenfuls_join_into_the_full_page() {
        let (w, h, total) = (4, 50, 180);
        let full = page(total, w);
        let mut s = Stitcher::new(w, h);
        assert_eq!(s.add(view(&full, w, 0, h)), Step::Added(h));
        assert_eq!(s.add(view(&full, w, 30, h)), Step::Added(30));
        assert_eq!(s.add(view(&full, w, 60, h)), Step::Added(30));
        assert_eq!(s.add(view(&full, w, 90, h)), Step::Added(30));
        assert_eq!(s.add(view(&full, w, 130, h)), Step::Added(40));
        assert_eq!(s.add(view(&full, w, 130, h)), Step::End);
        let (px, width, rows) = s.finish();
        assert_eq!((width, rows), (w, total));
        assert_eq!(px, full);
    }

    #[test]
    fn a_fixed_header_and_footer_appear_once() {
        let (w, h) = (4, 40);
        let body = page(120, w);
        let header: Vec<u8> = [250u8, 1, 1, 255].repeat(w * 5);
        let footer: Vec<u8> = [1u8, 250, 1, 255].repeat(w * 3);
        // What the screen shows: header, 32 rows of page from `top`, footer.
        let screen = |top: usize| [header.clone(), view(&body, w, top, h - 8), footer.clone()].concat();
        let mut s = Stitcher::new(w, h);
        s.add(screen(0));
        assert_eq!(s.add(screen(20)), Step::Added(20));
        assert_eq!(s.add(screen(40)), Step::Added(20));
        assert_eq!(s.add(screen(40)), Step::End);
        let (px, _, rows) = s.finish();
        assert_eq!(rows, 5 + 72 + 3);
        assert_eq!(px, [header, view(&body, w, 0, 72), footer].concat());
    }

    #[test]
    fn a_fixed_button_in_a_corner_does_not_stop_the_join() {
        let (w, h, total) = (40, 60, 200);
        let full = page(total, w);
        // A 6 by 10 pixel button pinned near the bottom right of the screen, as on many sites.
        let with_button = |top: usize| {
            let mut v = view(&full, w, top, h);
            for y in 45..55 {
                for x in 30..36 {
                    let i = (y * w + x) * 4;
                    v[i..i + 4].copy_from_slice(&[9, 99, 199, 255]);
                }
            }
            v
        };
        let mut s = Stitcher::new(w, h);
        s.add(with_button(0));
        assert_eq!(s.add(with_button(36)), Step::Added(36));
        assert_eq!(s.add(with_button(72)), Step::Added(36));
        assert_eq!(s.finish().2, 72 + h);
    }

    #[test]
    fn seams_are_reported_where_each_band_was_joined() {
        let (w, h, total) = (4, 50, 180);
        let full = page(total, w);
        let mut s = Stitcher::new(w, h);
        s.add(view(&full, w, 0, h));
        assert!(s.seams().is_empty());
        for top in [30, 60, 90, 130, 130] {
            s.add(view(&full, w, top, h));
        }
        assert_eq!(s.seams(), vec![50, 80, 110, 140]);
        let (px, _, rows) = s.finish();
        assert_eq!(rows, total);
        // Each seam row is the first row of a joined band: the page row with the same index.
        for seam in [50usize, 80, 110, 140] {
            assert_eq!(&px[seam * w * 4..seam * w * 4 + 4], &full[seam * w * 4..seam * w * 4 + 4]);
        }
    }

    #[test]
    fn the_fixed_footer_counts_as_a_seam_at_its_final_row() {
        let (w, h) = (4, 40);
        let body = page(120, w);
        let header: Vec<u8> = [250u8, 1, 1, 255].repeat(w * 5);
        let footer: Vec<u8> = [1u8, 250, 1, 255].repeat(w * 3);
        let screen = |top: usize| [header.clone(), view(&body, w, top, h - 8), footer.clone()].concat();
        let mut s = Stitcher::new(w, h);
        s.add(screen(0));
        s.add(screen(20));
        s.add(screen(40));
        // 37 rows of the first screenful (header and body), two bands of 20, then the 3 footer rows at row 77.
        assert_eq!(s.seams(), vec![37, 57, 77]);
        assert_eq!(s.finish().2, 80);
    }

    #[test]
    fn a_screenful_that_does_not_match_stops_and_keeps_what_was_joined() {
        let (w, h) = (4, 30);
        let full = page(100, w);
        let mut s = Stitcher::new(w, h);
        s.add(view(&full, w, 0, h));
        let changed: Vec<u8> = page(100, w).iter().map(|b| b.wrapping_add(3)).collect();
        assert_eq!(s.add(view(&changed, w, 10, h)), Step::Lost);
        assert_eq!(s.finish().2, h);
    }
}
