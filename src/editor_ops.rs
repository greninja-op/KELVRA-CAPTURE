//! The image editor's model: the list of edit operations, the document they produce, undo and redo, the project file,
//! and a small software rasteriser that flattens a document onto the original pixels. Nothing here touches a window;
//! text and step numbers are the only parts drawn through GDI (Inter glyphs into a memory bitmap, used as coverage).
//!
//! Coordinates are image pixels of the image as it is at that point in the list (after earlier crops, resizes and
//! rotations), with (0, 0) at the top-left corner of the top-left pixel. Annotations are kept in the current image's
//! coordinates: a crop, resize or rotation maps every existing annotation into the new image, so the newest state is
//! always "transformed base image + annotations on top".

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::*;

use crate::gdi::{self, Dib};

/// Opacity of highlighter strokes.
pub const HIGHLIGHT_ALPHA: f32 = 0.35;
/// The largest side an image may be cropped or resized to.
pub const MAX_SIDE: u32 = 30_000;
/// Project file format version.
pub const PROJECT_VERSION: u32 = 1;

// -------------------------------------------------------------------------------------------------------------------
// Colours and geometry.

/// An opaque colour, stored in the project file as `"#RRGGBB"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// The colour of a GDI `COLORREF` (0x00BBGGRR).
    pub fn from_colorref(c: COLORREF) -> Rgb {
        Rgb((c.0 & 0xFF) as u8, ((c.0 >> 8) & 0xFF) as u8, ((c.0 >> 16) & 0xFF) as u8)
    }

    /// This colour as a GDI `COLORREF`.
    pub fn colorref(self) -> COLORREF {
        gdi::rgb(self.0, self.1, self.2)
    }

    /// `"#RRGGBB"`.
    pub fn hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.0, self.1, self.2)
    }

    /// Parses `"#RRGGBB"` (either case). `None` for anything else.
    pub fn parse(s: &str) -> Option<Rgb> {
        let h = s.strip_prefix('#')?;
        if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let v = u32::from_str_radix(h, 16).ok()?;
        Some(Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
    }
}

impl Serialize for Rgb {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for Rgb {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Rgb::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("{s} is not a #RRGGBB colour")))
    }
}

/// A point in image pixels.
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Pt {
    pub x: f32,
    pub y: f32,
}

/// Shorthand for `Pt { x, y }`.
pub fn pt(x: f32, y: f32) -> Pt {
    Pt { x, y }
}

impl Pt {
    fn sub(self, o: Pt) -> Pt {
        pt(self.x - o.x, self.y - o.y)
    }
    fn add(self, o: Pt) -> Pt {
        pt(self.x + o.x, self.y + o.y)
    }
    fn mul(self, k: f32) -> Pt {
        pt(self.x * k, self.y * k)
    }
    fn len(self) -> f32 {
        (self.x * self.x + self.y * self.y).sqrt()
    }
    /// Distance to another point.
    pub fn dist(self, o: Pt) -> f32 {
        self.sub(o).len()
    }
}

/// An axis-aligned box in image pixels, always normalised (`x0 <= x1`, `y0 <= y1`).
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Bx {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Bx {
    /// The box spanned by two corners, in any order.
    pub fn new(a: Pt, b: Pt) -> Bx {
        Bx { x0: a.x.min(b.x), y0: a.y.min(b.y), x1: a.x.max(b.x), y1: a.y.max(b.y) }
    }

    pub fn w(&self) -> f32 {
        self.x1 - self.x0
    }

    pub fn h(&self) -> f32 {
        self.y1 - self.y0
    }

    /// Whether `p` is inside, with `pad` extra on every side.
    pub fn contains(&self, p: Pt, pad: f32) -> bool {
        p.x >= self.x0 - pad && p.x <= self.x1 + pad && p.y >= self.y0 - pad && p.y <= self.y1 + pad
    }

    /// The same box moved by (dx, dy).
    pub fn offset(&self, dx: f32, dy: f32) -> Bx {
        Bx { x0: self.x0 + dx, y0: self.y0 + dy, x1: self.x1 + dx, y1: self.y1 + dy }
    }

    /// The box grown by `d` on every side.
    pub fn grow(&self, d: f32) -> Bx {
        Bx { x0: self.x0 - d, y0: self.y0 - d, x1: self.x1 + d, y1: self.y1 + d }
    }

    /// The box with both corners mapped through `f`, normalised again.
    pub fn map(&self, f: &dyn Fn(Pt) -> Pt) -> Bx {
        Bx::new(f(pt(self.x0, self.y0)), f(pt(self.x1, self.y1)))
    }

    /// The whole pixels the box touches in an image of `w` x `h`, as `(x0, y0, x1, y1)` with exclusive ends: every
    /// pixel with any part inside the box. `None` when that is empty.
    pub fn pixels(&self, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
        let clamp = |v: f32, max: u32| -> u32 {
            if v.is_nan() || v <= 0.0 {
                0
            } else if v >= max as f32 {
                max
            } else {
                v as u32
            }
        };
        let x0 = clamp(self.x0.floor(), w);
        let y0 = clamp(self.y0.floor(), h);
        let x1 = clamp(self.x1.ceil(), w);
        let y1 = clamp(self.y1.ceil(), h);
        (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
    }
}

/// Snaps the segment `a`-`b` to the nearest multiple of 45 degrees, keeping its length. Returns the new `b`.
pub fn snap45(a: Pt, b: Pt) -> Pt {
    let d = b.sub(a);
    let len = d.len();
    if len < 1e-3 {
        return b;
    }
    let step = std::f32::consts::FRAC_PI_4;
    let angle = (d.y.atan2(d.x) / step).round() * step;
    pt(a.x + len * angle.cos(), a.y + len * angle.sin())
}

/// Moves `b` so that `a`-`b` spans a square (the larger side wins), keeping the drag direction.
pub fn square(a: Pt, b: Pt) -> Pt {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let s = dx.abs().max(dy.abs());
    pt(a.x + s * if dx < 0.0 { -1.0 } else { 1.0 }, a.y + s * if dy < 0.0 { -1.0 } else { 1.0 })
}

/// The eight resize handles of a box: corners clockwise from top-left (0..4), then edge midpoints top, right,
/// bottom, left (4..8).
pub fn box_handles(b: &Bx) -> [Pt; 8] {
    let (cx, cy) = ((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0);
    [pt(b.x0, b.y0), pt(b.x1, b.y0), pt(b.x1, b.y1), pt(b.x0, b.y1), pt(cx, b.y0), pt(b.x1, cy), pt(cx, b.y1), pt(b.x0, cy)]
}

/// The box after dragging handle `idx` (see `box_handles`) of `b` to `p`. Corners keep the opposite corner fixed
/// and, with `square_it`, keep a square; edges move one side only.
pub fn resize_box(b: &Bx, idx: usize, p: Pt, square_it: bool) -> Bx {
    let c = box_handles(b);
    match idx {
        0..=3 => {
            let anchor = c[(idx + 2) % 4];
            Bx::new(anchor, if square_it { square(anchor, p) } else { p })
        }
        4 => Bx::new(pt(b.x0, p.y), pt(b.x1, b.y1)),
        5 => Bx::new(pt(b.x0, b.y0), pt(p.x, b.y1)),
        6 => Bx::new(pt(b.x0, b.y0), pt(b.x1, p.y)),
        7 => Bx::new(pt(p.x, b.y0), pt(b.x1, b.y1)),
        _ => *b,
    }
}

/// Distance from `p` to the segment `a`-`b`.
pub fn seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let ab = b.sub(a);
    let l2 = ab.x * ab.x + ab.y * ab.y;
    if l2 < 1e-9 {
        return p.dist(a);
    }
    let t = (((p.x - a.x) * ab.x + (p.y - a.y) * ab.y) / l2).clamp(0.0, 1.0);
    p.dist(a.add(ab.mul(t)))
}

fn cross(o: Pt, a: Pt, b: Pt) -> f32 {
    (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
}

/// Signed distance from `p` to the triangle `a b c`: negative inside.
fn tri_sd(p: Pt, a: Pt, b: Pt, c: Pt) -> f32 {
    let d = seg_dist(p, a, b).min(seg_dist(p, b, c)).min(seg_dist(p, c, a));
    let (s1, s2, s3) = (cross(a, b, p), cross(b, c, p), cross(c, a, p));
    let inside = (s1 >= 0.0 && s2 >= 0.0 && s3 >= 0.0) || (s1 <= 0.0 && s2 <= 0.0 && s3 <= 0.0);
    if inside {
        -d
    } else {
        d
    }
}

/// The head of an arrow from `from` to `to` drawn `width` wide: (tip, left corner, right corner, where the shaft
/// stops). `None` when the arrow is too short to have a direction.
pub fn arrow_head(from: Pt, to: Pt, width: f32) -> Option<(Pt, Pt, Pt, Pt)> {
    let d = to.sub(from);
    let len = d.len();
    if len < 1.0 {
        return None;
    }
    let dir = d.mul(1.0 / len);
    let perp = pt(-dir.y, dir.x);
    let head = (width * 3.5 + 9.0).min(len * 0.75);
    let half = head * 0.5;
    let base = to.sub(dir.mul(head));
    let shaft_end = to.sub(dir.mul(head * 0.6));
    Some((to, base.add(perp.mul(half)), base.sub(perp.mul(half)), shaft_end))
}

// -------------------------------------------------------------------------------------------------------------------
// Shapes, operations and the document.

/// One annotation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Shape {
    Arrow { from: Pt, to: Pt, color: Rgb, width: f32 },
    Line { from: Pt, to: Pt, color: Rgb, width: f32 },
    Rectangle { rect: Bx, color: Rgb, width: f32 },
    Ellipse { rect: Bx, color: Rgb, width: f32 },
    /// `at` is the top-left corner of the first line; `size` is the font size in pixels.
    Text { at: Pt, text: String, color: Rgb, size: f32 },
    /// A numbered circle centred on `at`, `size` pixels across. Its number is its position among the steps.
    Step { at: Pt, color: Rgb, size: f32 },
    Highlight { points: Vec<Pt>, color: Rgb, width: f32 },
    /// A strong box blur. Shapes of large text can stay recognisable; use `Redact` for private details.
    Blur { rect: Bx },
    /// An opaque fill: every covered pixel of the export is exactly `color`.
    Redact { rect: Bx, color: Rgb },
}

impl Shape {
    /// The same shape moved by (dx, dy).
    pub fn translate(&self, dx: f32, dy: f32) -> Shape {
        self.mapped(&|p| pt(p.x + dx, p.y + dy), 1.0)
    }

    /// The shape with every point mapped through `f` and every length (stroke, font size) scaled by `k`.
    pub fn mapped(&self, f: &dyn Fn(Pt) -> Pt, k: f32) -> Shape {
        let mut s = self.clone();
        match &mut s {
            Shape::Arrow { from, to, width, .. } | Shape::Line { from, to, width, .. } => {
                *from = f(*from);
                *to = f(*to);
                *width *= k;
            }
            Shape::Rectangle { rect, width, .. } | Shape::Ellipse { rect, width, .. } => {
                *rect = rect.map(f);
                *width *= k;
            }
            Shape::Text { at, size, .. } => {
                *at = f(*at);
                *size *= k;
            }
            Shape::Step { at, size, .. } => {
                *at = f(*at);
                *size *= k;
            }
            Shape::Highlight { points, width, .. } => {
                for p in points.iter_mut() {
                    *p = f(*p);
                }
                *width *= k;
            }
            Shape::Blur { rect } | Shape::Redact { rect, .. } => *rect = rect.map(f),
        }
        s
    }

    /// The colour, for shapes that have one the user picks.
    pub fn color(&self) -> Option<Rgb> {
        match self {
            Shape::Arrow { color, .. }
            | Shape::Line { color, .. }
            | Shape::Rectangle { color, .. }
            | Shape::Ellipse { color, .. }
            | Shape::Text { color, .. }
            | Shape::Redact { color, .. } => Some(*color),
            _ => None,
        }
    }

    /// The shape in another colour (unchanged for shapes without a user colour).
    pub fn with_color(&self, c: Rgb) -> Shape {
        let mut s = self.clone();
        match &mut s {
            Shape::Arrow { color, .. }
            | Shape::Line { color, .. }
            | Shape::Rectangle { color, .. }
            | Shape::Ellipse { color, .. }
            | Shape::Text { color, .. }
            | Shape::Redact { color, .. } => *color = c,
            _ => {}
        }
        s
    }

    /// The shape with another stroke width (lines, arrows, rectangles, ellipses, highlights) or size (text, steps).
    pub fn with_width(&self, v: f32) -> Shape {
        let mut s = self.clone();
        match &mut s {
            Shape::Arrow { width, .. }
            | Shape::Line { width, .. }
            | Shape::Rectangle { width, .. }
            | Shape::Ellipse { width, .. }
            | Shape::Highlight { width, .. } => *width = v,
            Shape::Text { size, .. } | Shape::Step { size, .. } => *size = v,
            _ => {}
        }
        s
    }

    /// The box of box-shaped annotations (rectangle, ellipse, blur, redaction).
    pub fn box_of(&self) -> Option<Bx> {
        match self {
            Shape::Rectangle { rect, .. } | Shape::Ellipse { rect, .. } | Shape::Blur { rect } | Shape::Redact { rect, .. } => Some(*rect),
            _ => None,
        }
    }

    /// The bounding box of what the shape paints.
    pub fn bounds(&self) -> Bx {
        match self {
            Shape::Arrow { from, to, width, .. } | Shape::Line { from, to, width, .. } => {
                let pad = if matches!(self, Shape::Arrow { .. }) { width * 3.5 + 9.0 } else { width / 2.0 };
                Bx::new(*from, *to).grow(pad)
            }
            Shape::Rectangle { rect, width, .. } | Shape::Ellipse { rect, width, .. } => rect.grow(width / 2.0),
            Shape::Text { at, text, size, .. } => {
                let (w, h) = text_extent(text, *size);
                Bx { x0: at.x, y0: at.y, x1: at.x + w.max(size * 0.3), y1: at.y + h }
            }
            Shape::Step { at, size, .. } => Bx::new(*at, *at).grow(size / 2.0),
            Shape::Highlight { points, width, .. } => {
                let mut b = points.first().map(|p| Bx::new(*p, *p)).unwrap_or_default();
                for p in points {
                    b = Bx { x0: b.x0.min(p.x), y0: b.y0.min(p.y), x1: b.x1.max(p.x), y1: b.y1.max(p.y) };
                }
                b.grow(width / 2.0)
            }
            Shape::Blur { rect } | Shape::Redact { rect, .. } => *rect,
        }
    }

    /// Whether a click at `p` picks this shape. `tol` is the slack in image pixels. Outlines are picked on their
    /// stroke; filled shapes, text, steps, blurs and redactions anywhere inside.
    pub fn hit(&self, p: Pt, tol: f32) -> bool {
        match self {
            Shape::Arrow { from, to, width, .. } => {
                if let Some((tip, l, r, _)) = arrow_head(*from, *to, *width) {
                    if tri_sd(p, tip, l, r) <= tol {
                        return true;
                    }
                }
                seg_dist(p, *from, *to) <= width / 2.0 + tol
            }
            Shape::Line { from, to, width, .. } => seg_dist(p, *from, *to) <= width / 2.0 + tol,
            Shape::Rectangle { rect, width, .. } => rect_sd(p, rect).abs() <= width / 2.0 + tol,
            Shape::Ellipse { rect, width, .. } => ellipse_dist(p, rect) <= width / 2.0 + tol,
            Shape::Highlight { points, width, .. } => {
                if points.len() == 1 {
                    return p.dist(points[0]) <= width / 2.0 + tol;
                }
                points.windows(2).any(|s| seg_dist(p, s[0], s[1]) <= width / 2.0 + tol)
            }
            Shape::Step { at, size, .. } => p.dist(*at) <= size / 2.0 + tol,
            Shape::Text { .. } | Shape::Blur { .. } | Shape::Redact { .. } => self.bounds().contains(p, tol),
        }
    }

    /// Resize handles: box corners and edges for box shapes, the two ends for lines and arrows, none otherwise.
    pub fn handles(&self) -> Vec<Pt> {
        match self {
            Shape::Arrow { from, to, .. } | Shape::Line { from, to, .. } => vec![*from, *to],
            _ => self.box_of().map(|b| box_handles(&b).to_vec()).unwrap_or_default(),
        }
    }

    /// The shape after dragging handle `idx` to `p`. `constrain` (Shift) keeps 45 degree angles or squares.
    pub fn drag_handle(&self, idx: usize, p: Pt, constrain: bool) -> Shape {
        let mut s = self.clone();
        match &mut s {
            Shape::Arrow { from, to, .. } | Shape::Line { from, to, .. } => {
                if idx == 0 {
                    *from = if constrain { snap45(*to, p) } else { p };
                } else {
                    *to = if constrain { snap45(*from, p) } else { p };
                }
            }
            Shape::Rectangle { rect, .. } | Shape::Ellipse { rect, .. } | Shape::Blur { rect } | Shape::Redact { rect, .. } => {
                *rect = resize_box(rect, idx, p, constrain);
            }
            _ => {}
        }
        s
    }
}

/// Signed distance to a rectangle outline in the max norm (sharp corners inside and out): negative inside.
fn rect_sd(p: Pt, r: &Bx) -> f32 {
    let (cx, cy) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
    let qx = (p.x - cx).abs() - r.w() / 2.0;
    let qy = (p.y - cy).abs() - r.h() / 2.0;
    qx.max(qy)
}

/// Approximate distance from `p` to the ellipse inscribed in `r` (accurate near the curve).
fn ellipse_dist(p: Pt, r: &Bx) -> f32 {
    let (a, b) = (r.w() / 2.0, r.h() / 2.0);
    let (cx, cy) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
    if a < 0.5 || b < 0.5 {
        return seg_dist(p, pt(r.x0, r.y0), pt(r.x1, r.y1));
    }
    let (x, y) = (p.x - cx, p.y - cy);
    let k0 = ((x / a).powi(2) + (y / b).powi(2)).sqrt();
    let k1 = ((x / (a * a)).powi(2) + (y / (b * b)).powi(2)).sqrt();
    if k1 < 1e-9 {
        return a.min(b);
    }
    (k0 * (k0 - 1.0) / k1).abs()
}

/// A raster step: what crops, resizes and rotations do to the pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    Crop { x: u32, y: u32, w: u32, h: u32 },
    Resize { w: u32, h: u32 },
    Rotate { clockwise: bool },
}

/// One edit. The project file stores the list of these, oldest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Adds an annotation on top of the others.
    Add { id: u32, shape: Shape },
    /// Replaces an annotation (moved, resized, recoloured, text edited). It keeps its place in the stack.
    Update { id: u32, shape: Shape },
    Remove { id: u32 },
    /// Keeps only `rect` of the current image.
    Crop { rect: Bx },
    /// Scales the current image to `width` x `height`.
    Resize { width: u32, height: u32 },
    /// Turns the image (and every annotation) a quarter turn.
    Rotate { clockwise: bool },
}

/// An annotation with its id.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: u32,
    pub shape: Shape,
}

/// The state a list of operations produces.
#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    /// Current image size, after the transforms.
    pub width: u32,
    pub height: u32,
    /// Raster steps from the original to the current image.
    pub transforms: Vec<Transform>,
    /// Annotations, bottom first, in current image coordinates.
    pub items: Vec<Item>,
}

impl Doc {
    /// A document with no edits on an image of `width` x `height`.
    pub fn new(width: u32, height: u32) -> Doc {
        Doc { width, height, transforms: Vec::new(), items: Vec::new() }
    }

    /// The document `ops` produce on an image of `width` x `height`. Invalid operations (an update of a missing id,
    /// an empty crop) are skipped.
    pub fn replay(width: u32, height: u32, ops: &[Op]) -> Doc {
        let mut d = Doc::new(width, height);
        for op in ops {
            d.apply(op);
        }
        d
    }

    /// Applies one operation.
    pub fn apply(&mut self, op: &Op) {
        match op {
            Op::Add { id, shape } => {
                if self.get(*id).is_none() {
                    self.items.push(Item { id: *id, shape: shape.clone() });
                }
            }
            Op::Update { id, shape } => {
                if let Some(it) = self.items.iter_mut().find(|it| it.id == *id) {
                    it.shape = shape.clone();
                }
            }
            Op::Remove { id } => self.items.retain(|it| it.id != *id),
            Op::Crop { rect } => {
                let Some((x0, y0, x1, y1)) = crop_pixels(rect, self.width, self.height) else { return };
                self.transforms.push(Transform::Crop { x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
                let (dx, dy) = (x0 as f32, y0 as f32);
                self.map_items(&|p| pt(p.x - dx, p.y - dy), 1.0);
                self.width = x1 - x0;
                self.height = y1 - y0;
            }
            Op::Resize { width, height } => {
                let (w, h) = (*width, *height);
                if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || (w, h) == (self.width, self.height) {
                    return;
                }
                let sx = w as f32 / self.width as f32;
                let sy = h as f32 / self.height as f32;
                self.transforms.push(Transform::Resize { w, h });
                self.map_items(&|p| pt(p.x * sx, p.y * sy), (sx + sy) / 2.0);
                self.width = w;
                self.height = h;
            }
            Op::Rotate { clockwise } => {
                let (w, h) = (self.width as f32, self.height as f32);
                self.transforms.push(Transform::Rotate { clockwise: *clockwise });
                let f = move |p: Pt| if *clockwise { pt(h - p.y, p.x) } else { pt(p.y, w - p.x) };
                for it in &mut self.items {
                    it.shape = match &it.shape {
                        // Text stays upright: its centre moves with the pixels.
                        Shape::Text { at, text, color, size } => {
                            let (tw, th) = text_extent(text, *size);
                            let c = f(pt(at.x + tw / 2.0, at.y + th / 2.0));
                            Shape::Text { at: pt(c.x - tw / 2.0, c.y - th / 2.0), text: text.clone(), color: *color, size: *size }
                        }
                        s => s.mapped(&f, 1.0),
                    };
                }
                std::mem::swap(&mut self.width, &mut self.height);
            }
        }
    }

    fn map_items(&mut self, f: &dyn Fn(Pt) -> Pt, k: f32) {
        for it in &mut self.items {
            it.shape = it.shape.mapped(f, k);
        }
    }

    /// The annotation with `id`.
    pub fn get(&self, id: u32) -> Option<&Shape> {
        self.items.iter().find(|it| it.id == id).map(|it| &it.shape)
    }

    /// The number a step shows: its position among the steps, from 1. `None` when `id` is not a step.
    pub fn step_number(&self, id: u32) -> Option<u32> {
        let mut n = 0;
        for it in &self.items {
            if let Shape::Step { .. } = it.shape {
                n += 1;
                if it.id == id {
                    return Some(n);
                }
            }
        }
        None
    }

    /// The number the next new step gets.
    pub fn next_step(&self) -> u32 {
        self.items.iter().filter(|it| matches!(it.shape, Shape::Step { .. })).count() as u32 + 1
    }

    /// The top-most annotation a click at `p` picks.
    pub fn pick(&self, p: Pt, tol: f32) -> Option<u32> {
        self.items.iter().rev().find(|it| it.shape.hit(p, tol)).map(|it| it.id)
    }
}

/// The whole pixels a crop keeps: the box rounded to the nearest pixel edges and clamped to the image.
pub fn crop_pixels(rect: &Bx, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let r = Bx { x0: rect.x0.round(), y0: rect.y0.round(), x1: rect.x1.round(), y1: rect.y1.round() };
    r.pixels(w, h)
}

// -------------------------------------------------------------------------------------------------------------------
// History.

/// Undo and redo over the operation list. `base` holds operations loaded from a project file (kept, but not undone);
/// each undo step is a group of operations added together (for example "Redact all").
#[derive(Clone, Debug, Default)]
pub struct History {
    base: Vec<Op>,
    steps: Vec<(u64, Vec<Op>)>,
    redo: Vec<(u64, Vec<Op>)>,
    counter: u64,
    saved: u64,
}

impl History {
    /// A history starting from `base` (the saved project's operations, or nothing).
    pub fn new(base: Vec<Op>) -> History {
        History { base, ..Default::default() }
    }

    /// Records a group of operations as one undo step and clears the redo list. Empty groups are ignored.
    pub fn push(&mut self, ops: Vec<Op>) {
        if ops.is_empty() {
            return;
        }
        self.counter += 1;
        self.steps.push((self.counter, ops));
        self.redo.clear();
    }

    /// Takes back the last step. False when there is nothing to undo.
    pub fn undo(&mut self) -> bool {
        match self.steps.pop() {
            Some(s) => {
                self.redo.push(s);
                true
            }
            None => false,
        }
    }

    /// Puts back the last undone step. False when there is nothing to redo.
    pub fn redo(&mut self) -> bool {
        match self.redo.pop() {
            Some(s) => {
                self.steps.push(s);
                true
            }
            None => false,
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.steps.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Every operation in effect, oldest first.
    pub fn ops(&self) -> Vec<Op> {
        let mut v = self.base.clone();
        for (_, s) in &self.steps {
            v.extend(s.iter().cloned());
        }
        v
    }

    fn top(&self) -> u64 {
        self.steps.last().map(|s| s.0).unwrap_or(0)
    }

    /// Whether the operations differ from the last save (or from the loaded project).
    pub fn dirty(&self) -> bool {
        self.top() != self.saved
    }

    /// Marks the current operations as saved.
    pub fn mark_saved(&mut self) {
        self.saved = self.top();
    }

    /// An id no annotation in this history (including the redo list) uses.
    pub fn next_id(&self) -> u32 {
        let mut max = 0;
        let all = self.base.iter().chain(self.steps.iter().flat_map(|s| s.1.iter())).chain(self.redo.iter().flat_map(|s| s.1.iter()));
        for op in all {
            if let Op::Add { id, .. } = op {
                max = max.max(*id);
            }
        }
        max + 1
    }
}

// -------------------------------------------------------------------------------------------------------------------
// Project file.

/// The project file (`<stem>.kcapture.json`): the edits of one capture.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub version: u32,
    /// The original's file name, for people reading the file.
    pub source: String,
    /// The original's size when the edits were made. Edits are not applied to an image of another size.
    pub width: u32,
    pub height: u32,
    pub ops: Vec<Op>,
}

impl Project {
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("The edits could not be written: {e}"))
    }

    pub fn from_json(s: &str) -> Result<Project, String> {
        let p: Project = serde_json::from_str(s).map_err(|e| format!("The saved edits could not be read: {e}"))?;
        if p.version > PROJECT_VERSION {
            return Err("The saved edits were made by a newer version of KELVRA Capture.".into());
        }
        Ok(p)
    }
}

// -------------------------------------------------------------------------------------------------------------------
// Raster.

/// BGRA pixels, top row first.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub px: Vec<u8>,
    pub w: u32,
    pub h: u32,
}

impl Image {
    /// A `w` x `h` image filled with one opaque colour.
    pub fn filled(w: u32, h: u32, c: Rgb) -> Image {
        Image { px: [c.2, c.1, c.0, 255].repeat(w as usize * h as usize), w, h }
    }

    /// BGRA of the pixel at (x, y).
    #[cfg(test)]
    pub fn at(&self, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * self.w as usize + x as usize) * 4;
        [self.px[i], self.px[i + 1], self.px[i + 2], self.px[i + 3]]
    }

    /// Whether any pixel is less than opaque.
    pub fn has_alpha(&self) -> bool {
        self.px.chunks_exact(4).any(|p| p[3] != 255)
    }
}

/// The part (x, y, w, h) of `img`.
pub fn crop_image(img: &Image, x: u32, y: u32, w: u32, h: u32) -> Image {
    let (x, y) = (x.min(img.w), y.min(img.h));
    let (w, h) = (w.min(img.w - x), h.min(img.h - y));
    let mut px = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let s = (row as usize * img.w as usize + x as usize) * 4;
        px.extend_from_slice(&img.px[s..s + w as usize * 4]);
    }
    Image { px, w, h }
}

/// `img` scaled to `w` x `h` (Catmull-Rom).
pub fn resize_image(img: &Image, w: u32, h: u32) -> Image {
    match image::RgbaImage::from_raw(img.w, img.h, img.px.clone()) {
        // Channels stay in BGRA order; the filter treats them the same.
        Some(src) => Image { px: image::imageops::resize(&src, w, h, image::imageops::FilterType::CatmullRom).into_raw(), w, h },
        None => Image::filled(w, h, Rgb(0, 0, 0)),
    }
}

/// `img` turned a quarter turn.
pub fn rotate_image(img: &Image, clockwise: bool) -> Image {
    let (w, h) = (img.w as usize, img.h as usize);
    let mut px = vec![0u8; w * h * 4];
    // New image is h wide and w tall.
    for ny in 0..w {
        for nx in 0..h {
            let (ox, oy) = if clockwise { (ny, h - 1 - nx) } else { (w - 1 - ny, nx) };
            let s = (oy * w + ox) * 4;
            let d = (ny * h + nx) * 4;
            px[d..d + 4].copy_from_slice(&img.px[s..s + 4]);
        }
    }
    Image { px, w: img.h, h: img.w }
}

/// The original after every raster step.
pub fn apply_transforms(orig: &Image, ts: &[Transform]) -> Image {
    let mut img = orig.clone();
    for t in ts {
        img = match *t {
            Transform::Crop { x, y, w, h } => crop_image(&img, x, y, w, h),
            Transform::Resize { w, h } => resize_image(&img, w, h),
            Transform::Rotate { clockwise } => rotate_image(&img, clockwise),
        };
    }
    img
}

/// The flattened image: the original with every edit applied.
pub fn render(orig: &Image, doc: &Doc) -> Image {
    let mut img = apply_transforms(orig, &doc.transforms);
    draw_items(&mut img, doc, None);
    img
}

/// Draws the annotations of `doc` (except `skip`) onto `img`, bottom first.
pub fn draw_items(img: &mut Image, doc: &Doc, skip: Option<u32>) {
    let mut step = 0;
    for it in &doc.items {
        if let Shape::Step { .. } = it.shape {
            step += 1;
        }
        if Some(it.id) != skip {
            draw_shape(img, &it.shape, step);
        }
    }
}

/// Coverage of a shape over part of the image, combined with `max` so overlapping parts blend once.
struct Mask {
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    cov: Vec<f32>,
}

impl Mask {
    fn new(b: Bx, img: &Image) -> Option<Mask> {
        let (x0, y0, x1, y1) = b.pixels(img.w, img.h)?;
        let (w, h) = (x1 - x0, y1 - y0);
        Some(Mask { x0, y0, w, h, cov: vec![0.0; w as usize * h as usize] })
    }

    /// Adds coverage `f(x, y)` (pixel centres) over the part of `b` inside the mask.
    fn stamp(&mut self, b: Bx, f: impl Fn(Pt) -> f32) {
        let x0 = (b.x0.floor().max(self.x0 as f32) as u32).min(self.x0 + self.w);
        let y0 = (b.y0.floor().max(self.y0 as f32) as u32).min(self.y0 + self.h);
        let x1 = (b.x1.ceil().max(0.0) as u32).min(self.x0 + self.w);
        let y1 = (b.y1.ceil().max(0.0) as u32).min(self.y0 + self.h);
        for y in y0..y1 {
            for x in x0..x1 {
                let c = f(pt(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0);
                if c > 0.0 {
                    let i = ((y - self.y0) * self.w + (x - self.x0)) as usize;
                    if c > self.cov[i] {
                        self.cov[i] = c;
                    }
                }
            }
        }
    }

    /// A round-capped segment `hw` either side of `a`-`b`.
    fn segment(&mut self, a: Pt, b: Pt, hw: f32) {
        self.stamp(Bx::new(a, b).grow(hw + 1.0), |p| hw + 0.5 - seg_dist(p, a, b));
    }
}

fn blend_px(px: &mut [u8], c: Rgb, a: f32) {
    let inv = 1.0 - a;
    px[0] = (px[0] as f32 * inv + c.2 as f32 * a + 0.5) as u8;
    px[1] = (px[1] as f32 * inv + c.1 as f32 * a + 0.5) as u8;
    px[2] = (px[2] as f32 * inv + c.0 as f32 * a + 0.5) as u8;
    px[3] = (px[3] as f32 * inv + 255.0 * a + 0.5) as u8;
}

fn blend_mask(img: &mut Image, m: &Mask, c: Rgb, alpha: f32) {
    for y in 0..m.h {
        for x in 0..m.w {
            let cov = m.cov[(y * m.w + x) as usize];
            if cov > 0.0 {
                let i = (((m.y0 + y) * img.w + m.x0 + x) * 4) as usize;
                blend_px(&mut img.px[i..i + 4], c, cov * alpha);
            }
        }
    }
}

/// Text colour on coral step circles (the panel colour, as on Primary buttons).
const STEP_TEXT: Rgb = Rgb(0x1A, 0x19, 0x18);

/// Draws one annotation. `number` is shown by steps.
pub fn draw_shape(img: &mut Image, shape: &Shape, number: u32) {
    match shape {
        Shape::Line { from, to, color, width } => {
            let hw = width.max(0.5) / 2.0;
            if let Some(mut m) = Mask::new(Bx::new(*from, *to).grow(hw + 1.0), img) {
                m.segment(*from, *to, hw);
                blend_mask(img, &m, *color, 1.0);
            }
        }
        Shape::Arrow { from, to, color, width } => {
            let hw = width.max(0.5) / 2.0;
            let Some(mut m) = Mask::new(shape.bounds().grow(1.0), img) else { return };
            match arrow_head(*from, *to, *width) {
                Some((tip, l, r, shaft_end)) => {
                    m.segment(*from, shaft_end, hw);
                    let b = Bx::new(tip, l).grow(1.0);
                    let b = Bx { x0: b.x0.min(r.x - 1.0), y0: b.y0.min(r.y - 1.0), x1: b.x1.max(r.x + 1.0), y1: b.y1.max(r.y + 1.0) };
                    m.stamp(b, |p| 0.5 - tri_sd(p, tip, l, r));
                }
                None => m.segment(*from, *to, hw),
            }
            blend_mask(img, &m, *color, 1.0);
        }
        Shape::Rectangle { rect, color, width } => {
            let hw = width.max(0.5) / 2.0;
            let b = rect.grow(hw + 1.0);
            if let Some(mut m) = Mask::new(b, img) {
                m.stamp(b, |p| hw + 0.5 - rect_sd(p, rect).abs());
                blend_mask(img, &m, *color, 1.0);
            }
        }
        Shape::Ellipse { rect, color, width } => {
            let hw = width.max(0.5) / 2.0;
            let b = rect.grow(hw + 1.0);
            if let Some(mut m) = Mask::new(b, img) {
                m.stamp(b, |p| hw + 0.5 - ellipse_dist(p, rect));
                blend_mask(img, &m, *color, 1.0);
            }
        }
        Shape::Highlight { points, color, width } => {
            let hw = width.max(1.0) / 2.0;
            let Some(mut m) = Mask::new(shape.bounds().grow(1.0), img) else { return };
            if points.len() == 1 {
                m.segment(points[0], points[0], hw);
            }
            for s in points.windows(2) {
                m.segment(s[0], s[1], hw);
            }
            blend_mask(img, &m, *color, HIGHLIGHT_ALPHA);
        }
        Shape::Step { at, color, size } => {
            let r = size.max(4.0) / 2.0;
            let b = Bx::new(*at, *at).grow(r + 1.0);
            if let Some(mut m) = Mask::new(b, img) {
                m.stamp(b, |p| r + 0.5 - p.dist(*at));
                blend_mask(img, &m, *color, 1.0);
            }
            if let Some(t) = text_mask(&number.to_string(), size * 0.5, 700) {
                // Centre the glyphs' ink, not their line box, so the number sits in the middle of the circle.
                if let Some((ix0, iy0, ix1, iy1)) = t.ink() {
                    let ox = at.x - (ix0 + ix1) as f32 / 2.0;
                    let oy = at.y - (iy0 + iy1) as f32 / 2.0;
                    t.blend(img, ox.round() as i32, oy.round() as i32, STEP_TEXT);
                }
            }
        }
        Shape::Text { at, text, color, size } => draw_text(img, *at, text, *color, *size),
        Shape::Blur { rect } => {
            if let Some((x0, y0, x1, y1)) = rect.pixels(img.w, img.h) {
                let r = (((x1 - x0).min(y1 - y0)) as f32 / 4.0).clamp(6.0, 32.0) as usize;
                blur_region(img, x0 as usize, y0 as usize, x1 as usize, y1 as usize, r);
            }
        }
        Shape::Redact { rect, color } => {
            if let Some((x0, y0, x1, y1)) = rect.pixels(img.w, img.h) {
                let fill = [color.2, color.1, color.0, 255];
                for y in y0..y1 {
                    for x in x0..x1 {
                        let i = ((y * img.w + x) * 4) as usize;
                        img.px[i..i + 4].copy_from_slice(&fill);
                    }
                }
            }
        }
    }
}

/// Three box-blur passes each way over (x0..x1, y0..y1), sampling only inside the region.
fn blur_region(img: &mut Image, x0: usize, y0: usize, x1: usize, y1: usize, r: usize) {
    let (w, h) = (x1 - x0, y1 - y0);
    if w == 0 || h == 0 {
        return;
    }
    let iw = img.w as usize;
    let mut buf: Vec<[f32; 3]> = Vec::with_capacity(w * h);
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * iw + x) * 4;
            buf.push([img.px[i] as f32, img.px[i + 1] as f32, img.px[i + 2] as f32]);
        }
    }
    let mut tmp = buf.clone();
    for _ in 0..3 {
        box_pass(&buf, &mut tmp, w, h, r, true);
        box_pass(&tmp, &mut buf, w, h, r, false);
    }
    for y in 0..h {
        for x in 0..w {
            let i = ((y0 + y) * iw + x0 + x) * 4;
            let v = buf[y * w + x];
            for c in 0..3 {
                img.px[i + c] = (v[c] + 0.5).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn box_pass(src: &[[f32; 3]], dst: &mut [[f32; 3]], w: usize, h: usize, r: usize, horizontal: bool) {
    let (n, lines) = if horizontal { (w, h) } else { (h, w) };
    let idx = |line: usize, k: usize| if horizontal { line * w + k } else { k * w + line };
    let r = r as isize;
    let span = (2 * r + 1) as f32;
    let clamp = |k: isize| k.clamp(0, n as isize - 1) as usize;
    for line in 0..lines {
        let mut sum = [0.0f32; 3];
        for k in -r..=r {
            let v = src[idx(line, clamp(k))];
            for c in 0..3 {
                sum[c] += v[c];
            }
        }
        for k in 0..n {
            dst[idx(line, k)] = [sum[0] / span, sum[1] / span, sum[2] / span];
            let add = src[idx(line, clamp(k as isize + r + 1))];
            let sub = src[idx(line, clamp(k as isize - r))];
            for c in 0..3 {
                sum[c] += add[c] - sub[c];
            }
        }
    }
}

// -------------------------------------------------------------------------------------------------------------------
// Text through GDI.

/// An Inter font with grayscale anti-aliasing, so glyph pixels can be read as coverage.
struct TextFont(HFONT);

impl TextFont {
    fn new(px: f32, weight: i32) -> TextFont {
        let h = -(px.round().clamp(1.0, 2000.0) as i32);
        let f = unsafe {
            CreateFontW(
                h,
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
                ANTIALIASED_QUALITY,
                (DEFAULT_PITCH.0 as u32) | (FF_DONTCARE.0 as u32),
                w!("Inter"),
            )
        };
        TextFont(f)
    }
}

impl Drop for TextFont {
    fn drop(&mut self) {
        gdi::delete_font(self.0);
    }
}

/// Line widths and the line height of `text` in `dc`'s current font.
fn layout(dc: HDC, text: &str) -> (Vec<(Vec<u16>, f32)>, f32) {
    let mut tm = TEXTMETRICW::default();
    unsafe {
        let _ = GetTextMetricsW(dc, &mut tm);
    }
    let lines = text
        .split('\n')
        .map(|l| {
            let wide: Vec<u16> = l.encode_utf16().collect();
            let mut sz = SIZE::default();
            if !wide.is_empty() {
                unsafe {
                    let _ = GetTextExtentPoint32W(dc, &wide, &mut sz);
                }
            }
            (wide, sz.cx as f32)
        })
        .collect();
    (lines, tm.tmHeight.max(1) as f32)
}

/// Runs `f` with a scratch DC holding the font for `size`.
fn with_font<R>(size: f32, weight: i32, f: impl FnOnce(HDC) -> R) -> Option<R> {
    let dib = Dib::new(1, 1)?;
    let font = TextFont::new(size, weight);
    unsafe {
        let old = SelectObject(dib.dc, HGDIOBJ(font.0 .0));
        let r = f(dib.dc);
        SelectObject(dib.dc, old);
        Some(r)
    }
}

/// Width and height of `text` (multi-line) at `size` pixels, in the annotation font.
pub fn text_extent(text: &str, size: f32) -> (f32, f32) {
    with_font(size, 600, |dc| {
        let (lines, lh) = layout(dc, text);
        (lines.iter().map(|l| l.1).fold(0.0, f32::max), lh * lines.len() as f32)
    })
    .unwrap_or((0.0, size))
}

/// Where the caret goes for byte offset `caret` of `text`: (x, y, line height), relative to the text's top-left.
pub fn caret_pos(text: &str, size: f32, caret: usize) -> (f32, f32, f32) {
    let caret = caret.min(text.len());
    let before = text.get(..caret).unwrap_or(text);
    let line = before.rsplit('\n').next().unwrap_or("");
    let row = before.matches('\n').count();
    with_font(size, 600, |dc| {
        let (lines, lh) = layout(dc, line);
        (lines.first().map(|l| l.1).unwrap_or(0.0), row as f32 * lh, lh)
    })
    .unwrap_or((0.0, 0.0, size))
}

/// The byte offset in `text` nearest to the point (x, y) relative to the text's top-left.
pub fn caret_at(text: &str, size: f32, x: f32, y: f32) -> usize {
    with_font(size, 600, |dc| {
        let (_, lh) = layout(dc, "");
        let row = (y / lh).floor().max(0.0) as usize;
        let mut start = 0;
        for (i, line) in text.split('\n').enumerate() {
            if i == row || start + line.len() >= text.len() {
                let mut best = (start, f32::MAX);
                for (off, _) in line.char_indices().chain(std::iter::once((line.len(), ' '))) {
                    let w = layout(dc, &line[..off]).0.first().map(|l| l.1).unwrap_or(0.0);
                    let d = (w - x).abs();
                    if d < best.1 {
                        best = (start + off, d);
                    }
                }
                return best.0;
            }
            start += line.len() + 1;
        }
        text.len()
    })
    .unwrap_or(text.len())
}

/// Glyph coverage of some text, 0..1 per pixel, with the text's top-left at (`pad`, `pad`).
struct TextMask {
    w: usize,
    h: usize,
    pad: i32,
    cov: Vec<f32>,
}

impl TextMask {
    /// The bounding box of the ink (pixels with coverage), as (x0, y0, x1, y1) relative to the text's top-left.
    fn ink(&self) -> Option<(i32, i32, i32, i32)> {
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for y in 0..self.h {
            for x in 0..self.w {
                if self.cov[y * self.w + x] > 0.1 {
                    x0 = x0.min(x as i32);
                    y0 = y0.min(y as i32);
                    x1 = x1.max(x as i32 + 1);
                    y1 = y1.max(y as i32 + 1);
                }
            }
        }
        (x0 < x1).then_some((x0 - self.pad, y0 - self.pad, x1 - self.pad, y1 - self.pad))
    }

    /// Blends the text in `c` with its top-left at (x, y) of `img`.
    fn blend(&self, img: &mut Image, x: i32, y: i32, c: Rgb) {
        for my in 0..self.h {
            let iy = y - self.pad + my as i32;
            if iy < 0 || iy >= img.h as i32 {
                continue;
            }
            for mx in 0..self.w {
                let ix = x - self.pad + mx as i32;
                if ix < 0 || ix >= img.w as i32 {
                    continue;
                }
                let a = self.cov[my * self.w + mx];
                if a > 0.0 {
                    let i = ((iy as u32 * img.w + ix as u32) * 4) as usize;
                    blend_px(&mut img.px[i..i + 4], c, a);
                }
            }
        }
    }
}

/// Renders `text` white on black in a memory bitmap and reads the result back as coverage.
fn text_mask(text: &str, size: f32, weight: i32) -> Option<TextMask> {
    if text.trim().is_empty() {
        return None;
    }
    let font = TextFont::new(size, weight);
    let probe = Dib::new(1, 1)?;
    let (lines, lh) = unsafe {
        let old = SelectObject(probe.dc, HGDIOBJ(font.0 .0));
        let r = layout(probe.dc, text);
        SelectObject(probe.dc, old);
        r
    };
    let tw = lines.iter().map(|l| l.1).fold(0.0, f32::max);
    let pad = (size * 0.25).ceil() as i32 + 2;
    let w = tw.ceil() as i32 + pad * 2;
    let h = (lh * lines.len() as f32).ceil() as i32 + pad * 2;
    if w <= 0 || h <= 0 || (w as i64 * h as i64) > 200_000_000 {
        return None;
    }
    let dib = Dib::new(w, h)?;
    unsafe {
        std::ptr::write_bytes(dib.bits, 0, (w * h * 4) as usize);
        let old = SelectObject(dib.dc, HGDIOBJ(font.0 .0));
        SetBkMode(dib.dc, TRANSPARENT);
        SetTextColor(dib.dc, gdi::rgb(255, 255, 255));
        for (i, (wide, _)) in lines.iter().enumerate() {
            if !wide.is_empty() {
                let _ = TextOutW(dib.dc, pad, pad + (i as f32 * lh) as i32, wide);
            }
        }
        let _ = GdiFlush();
        SelectObject(dib.dc, old);
    }
    let bits = unsafe { std::slice::from_raw_parts(dib.bits, (w * h * 4) as usize) };
    let cov = bits.chunks_exact(4).map(|p| p[0].max(p[1]).max(p[2]) as f32 / 255.0).collect();
    Some(TextMask { w: w as usize, h: h as usize, pad, cov })
}

fn draw_text(img: &mut Image, at: Pt, text: &str, c: Rgb, size: f32) {
    if let Some(m) = text_mask(text, size, 600) {
        m.blend(img, at.x.round() as i32, at.y.round() as i32, c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Rgb = Rgb(0xEF, 0x44, 0x44);

    fn line(id: u32, x: f32) -> Op {
        Op::Add { id, shape: Shape::Line { from: pt(x, 1.0), to: pt(x + 5.0, 1.0), color: RED, width: 2.0 } }
    }

    #[test]
    fn undo_and_redo_walk_the_operation_list() {
        let mut h = History::new(Vec::new());
        assert!(!h.dirty() && !h.can_undo());
        h.push(vec![line(1, 0.0)]);
        h.push(vec![line(2, 10.0), line(3, 20.0)]);
        h.push(vec![Op::Remove { id: 1 }]);
        assert_eq!(h.ops().len(), 4);
        assert!(h.dirty());
        h.mark_saved();
        assert!(!h.dirty());
        assert!(h.undo());
        assert!(h.dirty());
        assert!(h.undo());
        assert_eq!(h.ops(), vec![line(1, 0.0)]);
        assert!(h.redo());
        assert_eq!(h.ops().len(), 3);
        // A new edit after undo drops the redo list.
        h.push(vec![line(4, 30.0)]);
        assert!(!h.can_redo());
        assert!(!h.redo());
        assert_eq!(h.next_id(), 5);
        while h.undo() {}
        assert!(h.ops().is_empty());
        assert!(!h.undo());
    }

    #[test]
    fn loaded_operations_stay_and_are_not_undone() {
        let mut h = History::new(vec![line(7, 0.0)]);
        assert!(!h.dirty());
        assert!(!h.undo());
        assert_eq!(h.next_id(), 8);
        h.push(vec![Op::Remove { id: 7 }]);
        assert!(Doc::replay(50, 50, &h.ops()).items.is_empty());
        assert!(h.undo());
        assert_eq!(Doc::replay(50, 50, &h.ops()).items.len(), 1);
    }

    #[test]
    fn every_operation_survives_a_json_round_trip() {
        let c = Rgb(0x60, 0xA5, 0xFA);
        let b = Bx::new(pt(1.5, 2.25), pt(30.0, 40.0));
        let ops = vec![
            Op::Add { id: 1, shape: Shape::Arrow { from: pt(0.1, 0.2), to: pt(10.0, 20.0), color: c, width: 4.0 } },
            Op::Add { id: 2, shape: Shape::Line { from: pt(1.0, 2.0), to: pt(3.0, 4.0), color: c, width: 2.0 } },
            Op::Add { id: 3, shape: Shape::Rectangle { rect: b, color: c, width: 8.0 } },
            Op::Add { id: 4, shape: Shape::Ellipse { rect: b, color: c, width: 2.0 } },
            Op::Add { id: 5, shape: Shape::Text { at: pt(5.0, 6.0), text: "Line one\n\"two\"".into(), color: c, size: 24.0 } },
            Op::Add { id: 6, shape: Shape::Step { at: pt(9.0, 9.0), color: c, size: 36.0 } },
            Op::Add { id: 7, shape: Shape::Highlight { points: vec![pt(0.0, 0.0), pt(4.0, 1.0)], color: c, width: 20.0 } },
            Op::Add { id: 8, shape: Shape::Blur { rect: b } },
            Op::Add { id: 9, shape: Shape::Redact { rect: b, color: Rgb(0, 0, 0) } },
            Op::Update { id: 2, shape: Shape::Line { from: pt(0.0, 0.0), to: pt(1.0, 1.0), color: c, width: 4.0 } },
            Op::Remove { id: 4 },
            Op::Crop { rect: b },
            Op::Resize { width: 10, height: 12 },
            Op::Rotate { clockwise: false },
        ];
        let p = Project { version: PROJECT_VERSION, source: "a.png".into(), width: 100, height: 80, ops };
        let json = p.to_json().unwrap();
        assert!(json.contains("\"op\": \"add\"") && json.contains("\"kind\": \"redact\"") && json.contains("#60A5FA"));
        assert_eq!(Project::from_json(&json).unwrap(), p);
        assert!(Project::from_json("{\"version\": 99, \"source\": \"\", \"width\": 1, \"height\": 1, \"ops\": []}").is_err());
        assert!(Project::from_json("not json").is_err());
    }

    #[test]
    fn colours_parse_only_as_hex_triplets() {
        assert_eq!(Rgb::parse("#d97757"), Some(Rgb(0xD9, 0x77, 0x57)));
        assert_eq!(Rgb::from_colorref(crate::gdi::ACCENT), Rgb(0xD9, 0x77, 0x57));
        assert_eq!(Rgb::parse("#+12345"), None);
        assert_eq!(Rgb::parse("D97757"), None);
        assert_eq!(Rgb::parse("#D9775"), None);
    }

    #[test]
    fn rotation_moves_annotations_with_the_pixels() {
        let shape = Shape::Rectangle { rect: Bx::new(pt(10.0, 5.0), pt(20.0, 15.0)), color: RED, width: 2.0 };
        let ops = vec![Op::Add { id: 1, shape: shape.clone() }, Op::Rotate { clockwise: true }];
        let d = Doc::replay(100, 50, &ops);
        assert_eq!((d.width, d.height), (50, 100));
        // (x, y) -> (H - y, x)
        assert_eq!(d.get(1).unwrap().box_of().unwrap(), Bx::new(pt(35.0, 10.0), pt(45.0, 20.0)));
        // Four turns are the identity, both ways.
        let mut four = vec![Op::Add { id: 1, shape: shape.clone() }];
        four.extend(vec![Op::Rotate { clockwise: false }; 4]);
        let d4 = Doc::replay(100, 50, &four);
        assert_eq!((d4.width, d4.height), (100, 50));
        assert_eq!(d4.get(1), Some(&shape));

        // The raster turns the same way: a marked pixel lands where its annotation went.
        let mut img = Image::filled(4, 2, Rgb(0, 0, 0));
        img.px[(1 * 4 + 3) * 4..(1 * 4 + 3) * 4 + 4].copy_from_slice(&[9, 9, 9, 255]); // pixel (3, 1)
        let cw = rotate_image(&img, true);
        assert_eq!((cw.w, cw.h), (2, 4));
        // centre (3.5, 1.5) -> (2 - 1.5, 3.5) = pixel (0, 3)
        assert_eq!(cw.at(0, 3), [9, 9, 9, 255]);
        let ccw = rotate_image(&img, false);
        // centre (3.5, 1.5) -> (1.5, 4 - 3.5) = pixel (1, 0)
        assert_eq!(ccw.at(1, 0), [9, 9, 9, 255]);
        assert_eq!(rotate_image(&cw, false), img);
    }

    #[test]
    fn crop_and_resize_change_the_size_and_move_annotations() {
        let ops = vec![
            Op::Add { id: 1, shape: Shape::Step { at: pt(20.0, 20.0), color: RED, size: 10.0 } },
            Op::Crop { rect: Bx::new(pt(60.2, 39.6), pt(10.4, 10.0)) },
        ];
        let d = Doc::replay(100, 80, &ops);
        assert_eq!((d.width, d.height), (50, 30));
        assert_eq!(d.transforms, vec![Transform::Crop { x: 10, y: 10, w: 50, h: 30 }]);
        assert_eq!(d.get(1), Some(&Shape::Step { at: pt(10.0, 10.0), color: RED, size: 10.0 }));
        // Crops are clamped to the image; empty crops are ignored.
        let d2 = Doc::replay(100, 80, &[Op::Crop { rect: Bx::new(pt(-50.0, -50.0), pt(500.0, 40.0)) }]);
        assert_eq!((d2.width, d2.height), (100, 40));
        let d3 = Doc::replay(100, 80, &[Op::Crop { rect: Bx::new(pt(200.0, 0.0), pt(300.0, 10.0)) }]);
        assert_eq!((d3.width, d3.height), (100, 80));
        assert!(d3.transforms.is_empty());

        let mut ops2 = ops.clone();
        ops2.push(Op::Resize { width: 25, height: 15 });
        let d4 = Doc::replay(100, 80, &ops2);
        assert_eq!((d4.width, d4.height), (25, 15));
        assert_eq!(d4.get(1), Some(&Shape::Step { at: pt(5.0, 5.0), color: RED, size: 5.0 }));
        let img = render(&Image::filled(100, 80, Rgb(255, 255, 255)), &d4);
        assert_eq!((img.w, img.h), (25, 15));
        assert_eq!(img.px.len(), 25 * 15 * 4);
    }

    #[test]
    fn steps_number_themselves_by_order() {
        let step = |id: u32| Op::Add { id, shape: Shape::Step { at: pt(id as f32 * 10.0, 5.0), color: RED, size: 20.0 } };
        let mut h = History::new(Vec::new());
        h.push(vec![step(1)]);
        h.push(vec![line(2, 0.0)]);
        h.push(vec![step(3)]);
        h.push(vec![step(4)]);
        let d = Doc::replay(100, 100, &h.ops());
        assert_eq!((d.step_number(1), d.step_number(3), d.step_number(4)), (Some(1), Some(2), Some(3)));
        assert_eq!(d.step_number(2), None);
        assert_eq!(d.next_step(), 4);
        h.push(vec![Op::Remove { id: 1 }]);
        let d = Doc::replay(100, 100, &h.ops());
        assert_eq!((d.step_number(3), d.step_number(4)), (Some(1), Some(2)));
        assert_eq!(d.next_step(), 3);
    }

    #[test]
    fn redaction_fills_every_touched_pixel_exactly() {
        let mut img = Image::filled(40, 30, Rgb(200, 100, 50));
        draw_text(&mut img, pt(2.0, 2.0), "secret", Rgb(0, 0, 0), 14.0);
        let r = Bx::new(pt(3.4, 4.6), pt(20.2, 12.5));
        draw_shape(&mut img, &Shape::Redact { rect: r, color: Rgb(0xF5, 0xF1, 0xEA) }, 0);
        for y in 4..13 {
            for x in 3..21 {
                assert_eq!(img.at(x, y), [0xEA, 0xF1, 0xF5, 255]);
            }
        }
        assert_eq!(img.at(25, 20), [50, 100, 200, 255]);
    }

    #[test]
    fn strokes_are_anti_aliased_and_stay_inside_the_image() {
        let mut img = Image::filled(30, 30, Rgb(0, 0, 0));
        draw_shape(&mut img, &Shape::Line { from: pt(-10.0, 15.0), to: pt(50.0, 15.0), color: Rgb(255, 255, 255), width: 4.0 }, 0);
        assert_eq!(img.at(10, 14), [255, 255, 255, 255]);
        assert_eq!(img.at(10, 5), [0, 0, 0, 255]);
        // A diagonal line has partly covered edge pixels.
        let mut img2 = Image::filled(30, 30, Rgb(0, 0, 0));
        draw_shape(&mut img2, &Shape::Line { from: pt(2.0, 3.0), to: pt(27.0, 20.0), color: Rgb(255, 255, 255), width: 2.0 }, 0);
        assert!(img2.px.chunks_exact(4).any(|p| p[0] > 20 && p[0] < 235));
        // Highlights blend once even where segments overlap.
        let mut img3 = Image::filled(30, 30, Rgb(0, 0, 0));
        let pts = vec![pt(5.0, 15.0), pt(15.0, 15.0), pt(5.0, 15.0)];
        draw_shape(&mut img3, &Shape::Highlight { points: pts, color: Rgb(255, 255, 255), width: 6.0 }, 0);
        assert_eq!(img3.at(10, 15)[0], (255.0 * HIGHLIGHT_ALPHA + 0.5) as u8);
    }

    #[test]
    fn blur_mixes_only_inside_its_region() {
        let mut img = Image::filled(40, 40, Rgb(0, 0, 0));
        for y in 0..40 {
            for x in (0..40).step_by(2) {
                let i = (y * 40 + x) * 4;
                img.px[i..i + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
        let before = img.clone();
        draw_shape(&mut img, &Shape::Blur { rect: Bx::new(pt(10.0, 10.0), pt(30.0, 30.0)) }, 0);
        let v = img.at(20, 20)[0];
        assert!((110..=145).contains(&v), "blurred value {v}");
        assert_eq!(img.at(5, 5), before.at(5, 5));
        assert_eq!(img.at(31, 31), before.at(31, 31));
    }

    #[test]
    fn handles_resize_boxes_and_constrain_with_shift() {
        let b = Bx::new(pt(10.0, 10.0), pt(20.0, 30.0));
        assert_eq!(resize_box(&b, 2, pt(40.0, 35.0), false), Bx::new(pt(10.0, 10.0), pt(40.0, 35.0)));
        assert_eq!(resize_box(&b, 2, pt(40.0, 35.0), true), Bx::new(pt(10.0, 10.0), pt(40.0, 40.0)));
        assert_eq!(resize_box(&b, 0, pt(25.0, 12.0), false), Bx::new(pt(20.0, 12.0), pt(25.0, 30.0)));
        assert_eq!(resize_box(&b, 5, pt(50.0, 0.0), false), Bx::new(pt(10.0, 10.0), pt(50.0, 30.0)));
        let s = snap45(pt(0.0, 0.0), pt(10.0, 1.0));
        assert!((s.y).abs() < 1e-4 && (s.x - 101f32.sqrt()).abs() < 1e-3);
        let s = snap45(pt(0.0, 0.0), pt(10.0, 9.0));
        assert!((s.x - s.y).abs() < 1e-3);
        assert_eq!(square(pt(0.0, 0.0), pt(-5.0, 2.0)), pt(-5.0, 5.0));
    }

    #[test]
    fn picking_finds_the_top_annotation_under_the_pointer() {
        let mut d = Doc::new(200, 200);
        d.apply(&Op::Add { id: 1, shape: Shape::Redact { rect: Bx::new(pt(0.0, 0.0), pt(100.0, 100.0)), color: Rgb(0, 0, 0) } });
        d.apply(&Op::Add { id: 2, shape: Shape::Rectangle { rect: Bx::new(pt(20.0, 20.0), pt(80.0, 80.0)), color: RED, width: 4.0 } });
        assert_eq!(d.pick(pt(21.0, 50.0), 2.0), Some(2));
        assert_eq!(d.pick(pt(50.0, 50.0), 2.0), Some(1));
        assert_eq!(d.pick(pt(150.0, 150.0), 2.0), None);
    }
}
