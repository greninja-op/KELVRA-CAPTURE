//! Layout maths for the Library and the Viewer, kept apart from drawing so it is tested.

use windows::Win32::Foundation::RECT;

/// One Library tile: its shape (height / width) and how many columns it may span.
#[derive(Clone, Copy, Debug)]
pub struct Tile {
    pub ratio: f64,
    pub span: usize,
}

/// A tile's column span: very wide captures (2.2:1 or wider) take two columns when there are at least three.
pub fn span_for(ratio: f64, cols: usize) -> usize {
    if cols >= 3 && ratio <= 1.0 / 2.2 {
        2
    } else {
        1
    }
}

/// Columns for a width: as many as fit at `min_w` or wider.
pub fn columns(avail: i32, min_w: i32, gap: i32) -> usize {
    (((avail + gap) / (min_w + gap)).max(1)) as usize
}

/// Masonry placement. Each tile goes to the column (or pair of columns) whose bottom is highest, so a tall capture
/// takes one column while smaller ones stack beside it. Image height follows the capture's shape, capped at
/// `max_ratio` times the width (the whole capture is then shown letterboxed inside, never cropped). `caption` is the
/// text block below each image. Returns image rectangles (without caption) and the content height.
pub fn masonry(tiles: &[Tile], cols: usize, col_w: i32, gap: i32, caption: i32, min_h: i32, max_ratio: f64) -> (Vec<RECT>, i32) {
    let cols = cols.max(1);
    let mut heights = vec![0i32; cols];
    let mut out = Vec::with_capacity(tiles.len());
    for t in tiles {
        let span = t.span.clamp(1, cols);
        let width = span as i32 * col_w + (span as i32 - 1) * gap;
        let image_h = ((width as f64 * t.ratio.min(max_ratio)).round() as i32).max(min_h);
        let (mut best, mut best_top) = (0usize, i32::MAX);
        for c in 0..=cols - span {
            let top = *heights[c..c + span].iter().max().unwrap_or(&0);
            if top < best_top {
                best = c;
                best_top = top;
            }
        }
        let left = best as i32 * (col_w + gap);
        out.push(RECT { left, top: best_top, right: left + width, bottom: best_top + image_h });
        for h in &mut heights[best..best + span] {
            *h = best_top + image_h + caption + gap;
        }
    }
    let total = heights.iter().max().copied().unwrap_or(0) - if tiles.is_empty() { 0 } else { gap };
    (out, total.max(0))
}

/// The tile above or below `i`, by position on screen: the nearest one in that direction, preferring tiles that
/// overlap horizontally.
pub fn neighbor(rects: &[RECT], i: usize, down: bool) -> Option<usize> {
    let r = rects.get(i)?;
    let cx = (r.left + r.right) / 2;
    rects
        .iter()
        .enumerate()
        .filter(|(j, o)| *j != i && if down { o.top >= r.bottom } else { o.bottom <= r.top })
        .min_by_key(|(_, o)| {
            let gap = if down { o.top - r.bottom } else { r.top - o.bottom };
            let overlap = o.left < r.right && o.right > r.left;
            let ocx = (o.left + o.right) / 2;
            (if overlap { 0 } else { 1 }, gap, (ocx - cx).abs())
        })
        .map(|(j, _)| j)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Zoom {
    Fit,
    FitWidth,
    /// A fixed scale (1.0 is 100%).
    Scale(f64),
}

/// The display scale for an image of `w` x `h` in a view of `aw` x `ah`. Fit and Fit Width never enlarge.
pub fn scale_for(zoom: Zoom, w: f64, h: f64, aw: f64, ah: f64) -> f64 {
    match zoom {
        Zoom::Fit => (aw / w).min(ah / h).min(1.0),
        Zoom::FitWidth => (aw / w).min(1.0),
        Zoom::Scale(s) => s,
    }
}

/// How a capture opens in the Viewer: long screenshots (more than 2.5 times taller than wide) at Fit Width so the
/// text is readable, everything else at Fit.
pub fn initial_zoom(w: u32, h: u32) -> Zoom {
    if h as f64 > w as f64 * 2.5 {
        Zoom::FitWidth
    } else {
        Zoom::Fit
    }
}

/// Keeps a scroll offset inside the content: 0 when the content is smaller than the view.
pub fn clamp_pan(offset: f64, content: f64, view: f64) -> f64 {
    if content <= view {
        0.0
    } else {
        offset.clamp(0.0, content - view)
    }
}

pub const ZOOM_STEPS: [f64; 12] = [0.1, 0.25, 0.33, 0.5, 0.67, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 8.0];

pub fn zoom_step(current: f64, up: bool) -> f64 {
    if up {
        ZOOM_STEPS.iter().copied().find(|s| *s > current + 1e-6).unwrap_or(8.0)
    } else {
        ZOOM_STEPS.iter().rev().copied().find(|s| *s < current - 1e-6).unwrap_or(0.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(w: f64, h: f64, cols: usize) -> Tile {
        Tile { ratio: h / w, span: span_for(h / w, cols) }
    }

    /// The acceptance fixture: a long web page, a portrait phone screenshot, small landscape captures, a wide desktop
    /// screenshot and a video poster.
    fn fixture(cols: usize) -> Vec<Tile> {
        vec![
            tile(1280.0, 9000.0, cols), // long web page
            tile(1170.0, 2532.0, cols), // phone
            tile(640.0, 360.0, cols),
            tile(800.0, 450.0, cols),
            tile(5120.0, 1440.0, cols), // wide desktop
            tile(500.0, 300.0, cols),
            tile(1920.0, 1080.0, cols), // video poster
        ]
    }

    #[test]
    fn a_long_capture_is_a_tall_tile_with_small_ones_beside_it() {
        let (rects, _) = masonry(&fixture(4), 4, 200, 16, 40, 48, 4.0);
        let long = rects[0];
        assert_eq!(long.right - long.left, 200);
        assert_eq!(long.bottom - long.top, 800); // capped at 4x the width, shown letterboxed
        // The next tiles sit beside it, not below it.
        assert!(rects[1].top == 0 && rects[2].top == 0 && rects[3].top == 0);
        // Small landscape tiles stack in one column under each other while the long one is still beside them.
        assert!(rects[5].top < long.bottom);
    }

    #[test]
    fn wide_captures_span_two_columns_when_there_is_room() {
        let (rects, _) = masonry(&fixture(4), 4, 200, 16, 40, 48, 4.0);
        assert_eq!(rects[4].right - rects[4].left, 200 * 2 + 16);
        let (narrow, _) = masonry(&fixture(2), 2, 200, 16, 40, 48, 4.0);
        assert_eq!(narrow[4].right - narrow[4].left, 200);
    }

    #[test]
    fn tiles_never_overlap_and_keep_their_shape() {
        for cols in 1..6 {
            let tiles = fixture(cols);
            let (rects, total) = masonry(&tiles, cols, 180, 12, 30, 48, 4.0);
            for (i, a) in rects.iter().enumerate() {
                assert!(a.bottom <= total);
                for b in &rects[i + 1..] {
                    let overlap = a.left < b.right && b.left < a.right && a.top < b.bottom + 30 && b.top < a.bottom + 30;
                    assert!(!overlap, "cols {cols}: {a:?} {b:?}");
                }
            }
            // Landscape tiles keep their ratio exactly (within rounding).
            let r = rects[3];
            let w = (r.right - r.left) as f64;
            assert!((((r.bottom - r.top) as f64) - w * 450.0 / 800.0).abs() <= 1.0);
        }
    }

    #[test]
    fn up_and_down_move_by_position() {
        let (rects, _) = masonry(&fixture(3), 3, 200, 16, 40, 48, 4.0);
        // From a tile in the first row of column 2, Down goes to the tile under it in the same column.
        let i = 1;
        let below = neighbor(&rects, i, true).unwrap();
        assert!(rects[below].top >= rects[i].bottom);
        assert!(rects[below].left < rects[i].right && rects[below].right > rects[i].left);
        assert_eq!(neighbor(&rects, below, false), Some(i));
    }

    #[test]
    fn long_screenshots_open_at_fit_width_and_scroll() {
        assert_eq!(initial_zoom(1280, 9000), Zoom::FitWidth);
        assert_eq!(initial_zoom(1920, 1080), Zoom::Fit);
        let s = scale_for(Zoom::FitWidth, 1280.0, 9000.0, 1000.0, 800.0);
        assert!((s - 1000.0 / 1280.0).abs() < 1e-9);
        assert_eq!(clamp_pan(-5.0, 7000.0, 800.0), 0.0);
        assert_eq!(clamp_pan(9999.0, 7000.0, 800.0), 6200.0);
        assert_eq!(clamp_pan(50.0, 500.0, 800.0), 0.0);
        assert_eq!(scale_for(Zoom::Fit, 200.0, 100.0, 1000.0, 800.0), 1.0);
    }

    #[test]
    fn zoom_steps_go_up_and_down() {
        assert_eq!(zoom_step(1.0, true), 1.5);
        assert_eq!(zoom_step(1.0, false), 0.75);
        assert_eq!(zoom_step(0.8, true), 1.0);
        assert_eq!(zoom_step(8.0, true), 8.0);
    }
}
