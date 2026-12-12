//! Rectangle math for captures: drag normalization, clamping to a display, scaling to device
//! pixels, and cropping a frozen frame. Pure functions, covered by unit tests.

/// A rectangle in screen coordinates. `x` and `y` may be negative on displays left of or above
/// the primary one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Selections smaller than this on either side are treated as an accidental click.
pub const MIN_SELECTION_PX: u32 = 4;

impl Rect {
    pub fn right(&self) -> i64 {
        self.x as i64 + self.w as i64
    }

    pub fn bottom(&self) -> i64 {
        self.y as i64 + self.h as i64
    }

    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
}

/// The rectangle spanned by two drag points, whichever direction the drag went.
pub fn from_drag(a: (i32, i32), b: (i32, i32)) -> Rect {
    let x0 = a.0.min(b.0) as i64;
    let y0 = a.1.min(b.1) as i64;
    let x1 = a.0.max(b.0) as i64;
    let y1 = a.1.max(b.1) as i64;
    Rect {
        x: x0 as i32,
        y: y0 as i32,
        w: (x1 - x0).clamp(0, u32::MAX as i64) as u32,
        h: (y1 - y0).clamp(0, u32::MAX as i64) as u32,
    }
}

/// The part of `r` inside `bounds`, or `None` when they do not overlap.
pub fn clamp_to(r: Rect, bounds: Rect) -> Option<Rect> {
    let x0 = (r.x as i64).max(bounds.x as i64);
    let y0 = (r.y as i64).max(bounds.y as i64);
    let x1 = r.right().min(bounds.right());
    let y1 = r.bottom().min(bounds.bottom());
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Rect {
        x: x0 as i32,
        y: y0 as i32,
        w: (x1 - x0) as u32,
        h: (y1 - y0) as u32,
    })
}

/// True when a selection is big enough to save. Anything smaller stays in selection mode.
pub fn is_usable(r: Rect) -> bool {
    r.w >= MIN_SELECTION_PX && r.h >= MIN_SELECTION_PX
}

/// Converts a rectangle in logical (DPI-scaled) units to device pixels. Each edge is rounded on
/// its own, so neighbouring selections meet without a gap or an overlap.
pub fn to_device(r: Rect, scale: f64) -> Rect {
    let x0 = (r.x as f64 * scale).round() as i64;
    let y0 = (r.y as f64 * scale).round() as i64;
    let x1 = ((r.x as f64 + r.w as f64) * scale).round() as i64;
    let y1 = ((r.y as f64 + r.h as f64) * scale).round() as i64;
    Rect {
        x: x0 as i32,
        y: y0 as i32,
        w: (x1 - x0).max(0) as u32,
        h: (y1 - y0).max(0) as u32,
    }
}

/// `r` expressed relative to `origin`, so it can index a buffer that starts at `origin`.
pub fn relative_to(r: Rect, origin: Rect) -> Rect {
    Rect {
        x: r.x - origin.x,
        y: r.y - origin.y,
        w: r.w,
        h: r.h,
    }
}

/// Copies `r` out of an RGBA buffer that is `src_w` pixels wide. `r` must lie inside the buffer;
/// the caller checks that with [`clamp_to`] first.
pub fn crop_rgba(src: &[u8], src_w: u32, src_h: u32, r: Rect) -> Option<Vec<u8>> {
    if r.x < 0 || r.y < 0 {
        return None;
    }
    let (x, y) = (r.x as u64, r.y as u64);
    if x + r.w as u64 > src_w as u64 || y + r.h as u64 > src_h as u64 {
        return None;
    }
    let row = r.w as usize * 4;
    let mut out = Vec::with_capacity(row * r.h as usize);
    for line in 0..r.h as usize {
        let start = ((y as usize + line) * src_w as usize + x as usize) * 4;
        out.extend_from_slice(src.get(start..start + row)?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_in_any_direction_gives_the_same_rectangle() {
        let down_right = from_drag((10, 20), (110, 80));
        let up_left = from_drag((110, 80), (10, 20));
        assert_eq!(down_right, up_left);
        assert_eq!(down_right, Rect { x: 10, y: 20, w: 100, h: 60 });
    }

    #[test]
    fn negative_origins_on_left_and_top_displays_are_kept() {
        let r = from_drag((-1920, -300), (-1700, -100));
        assert_eq!(r, Rect { x: -1920, y: -300, w: 220, h: 200 });
    }

    #[test]
    fn clamping_keeps_only_the_part_on_the_display() {
        let display = Rect { x: 0, y: 0, w: 1920, h: 1080 };
        let spill = Rect { x: 1900, y: -50, w: 100, h: 100 };
        assert_eq!(clamp_to(spill, display), Some(Rect { x: 1900, y: 0, w: 20, h: 50 }));
        let off = Rect { x: 2000, y: 0, w: 10, h: 10 };
        assert_eq!(clamp_to(off, display), None);
    }

    #[test]
    fn tiny_selections_are_not_usable() {
        assert!(!is_usable(Rect { x: 0, y: 0, w: 3, h: 500 }));
        assert!(is_usable(Rect { x: 0, y: 0, w: 4, h: 4 }));
    }

    #[test]
    fn scaling_rounds_each_edge_so_neighbours_meet() {
        // At 150 % two adjacent logical rectangles must leave no gap in device pixels.
        let left = to_device(Rect { x: 0, y: 0, w: 101, h: 10 }, 1.5);
        let right = to_device(Rect { x: 101, y: 0, w: 99, h: 10 }, 1.5);
        assert_eq!(left.right(), right.x as i64);
        assert_eq!(left.w + right.w, 300);
    }

    #[test]
    fn secondary_monitor_coordinates_map_into_the_virtual_buffer() {
        let virtual_screen = Rect { x: -1920, y: 0, w: 3840, h: 1080 };
        let selection = Rect { x: -100, y: 50, w: 200, h: 100 };
        let rel = relative_to(selection, virtual_screen);
        assert_eq!(rel, Rect { x: 1820, y: 50, w: 200, h: 100 });
    }

    #[test]
    fn crop_copies_the_right_pixels() {
        // A 4x2 image where each pixel's red channel holds its own index.
        let src: Vec<u8> = (0..8u8).flat_map(|i| [i, 0, 0, 255]).collect();
        let cropped = crop_rgba(&src, 4, 2, Rect { x: 1, y: 1, w: 2, h: 1 }).unwrap();
        assert_eq!(cropped, vec![5, 0, 0, 255, 6, 0, 0, 255]);
        assert!(crop_rgba(&src, 4, 2, Rect { x: 3, y: 0, w: 2, h: 1 }).is_none());
    }
}
