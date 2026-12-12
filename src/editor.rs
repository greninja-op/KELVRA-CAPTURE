//! The image editor: annotate, crop, rotate, resize and redact a capture in its own window.
//!
//! The original PNG is never modified. Edits are a list of operations (`editor_ops::Op`) saved next to the capture
//! as `<stem>.kcapture.json`, plus a flattened `<stem> (annotated).png`. Reopening a capture with a project file
//! restores the edits. Everything is drawn with GDI in the KELVRA tokens; the canvas shows the document rendered by
//! the software rasteriser in `editor_ops`, so what is on screen is what Save writes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::editor_ops::{self as eo, pt, Bx, Doc, History, Image, Op, Project, Pt, Rgb, Shape};
use crate::gdi::{self, Dib};
use crate::ui::{self, Fonts, Hits, Kind};

const WM_APP_LOADED: u32 = WM_APP + 60;
const WM_APP_OCR: u32 = WM_APP + 61;
const TIMER_TOAST: usize = 1;
const TIMER_CARET: usize = 2;
const TOOLBAR_H: i32 = 52;
const CONTEXT_H: i32 = 44;
const STATUS_H: i32 = 30;
const CLASS: PCWSTR = w!("KelvraCaptureEditor");

const BLUE: COLORREF = gdi::rgb(0x60, 0xA5, 0xFA);
const BLACK: COLORREF = gdi::rgb(0, 0, 0);
/// Annotation colours.
const PALETTE: [COLORREF; 7] = [gdi::TEXT, gdi::ACCENT, gdi::STATUS_ERROR, gdi::STATUS_OK, BLUE, gdi::STATUS_BLOCKED, BLACK];
/// Redaction fills.
const REDACT_COLORS: [COLORREF; 2] = [BLACK, gdi::TEXT];
const STROKES: [f32; 3] = [2.0, 4.0, 8.0];
const STROKE_LABELS: [&str; 3] = ["2 px", "4 px", "8 px"];
/// Text sizes; step circles are `STEP_SCALE` times as wide.
const SIZES: [f32; 3] = [16.0, 24.0, 36.0];
const SIZE_LABELS: [&str; 3] = ["Small", "Medium", "Large"];
const STEP_SCALE: f32 = 1.5;
const MARKERS: [f32; 3] = [12.0, 20.0, 32.0];
const MARKER_LABELS: [&str; 3] = ["Thin", "Medium", "Wide"];

// -------------------------------------------------------------------------------------------------------------------
// File names.

fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}

/// `<stem> (annotated).png` next to the original: the flattened export Save writes.
pub fn annotated_path(original: &Path) -> PathBuf {
    original.with_file_name(format!("{} (annotated).png", stem(original)))
}

/// `<stem>.kcapture.json` next to the original: the list of edits Save writes.
pub fn project_path(original: &Path) -> PathBuf {
    original.with_file_name(format!("{}.kcapture.json", stem(original)))
}

/// True for `... (annotated).png` files, which the Library hides because they belong to their original.
pub fn is_derived(path: &Path) -> bool {
    path.file_name().map(|n| n.to_string_lossy().to_lowercase().ends_with(" (annotated).png")).unwrap_or(false)
}

/// What to share for a capture: its annotated export when one exists, else the original.
pub fn export_for(original: &Path) -> PathBuf {
    let a = annotated_path(original);
    if a.is_file() {
        a
    } else {
        original.to_path_buf()
    }
}

/// The original a derived file belongs to, when it exists; otherwise the path itself.
fn original_of(path: &Path) -> PathBuf {
    if is_derived(path) {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let base = &name[..name.len() - " (annotated).png".len()];
        let candidate = path.with_file_name(format!("{base}.png"));
        if candidate.is_file() {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// Writes the export and the project for `ops` on `orig`. With no operations, removes both, so the original is
/// shared again. Returns the export's path when one was written.
fn write_files(original: &Path, orig: &Image, ops: &[Op], keep_alpha: bool) -> Result<Option<PathBuf>, String> {
    let folder = original.parent().ok_or("The capture's folder is not available.")?;
    let (ann, proj) = (annotated_path(original), project_path(original));
    if ops.is_empty() {
        for p in [&ann, &proj] {
            match std::fs::remove_file(p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{} could not be removed: {e}.", p.display())),
            }
        }
        return Ok(None);
    }
    let doc = Doc::replay(orig.w, orig.h, ops);
    let img = eo::render(orig, &doc);
    let png = crate::save::encode_png_alpha(&img.px, img.w, img.h, keep_alpha)?;
    let project = Project {
        version: eo::PROJECT_VERSION,
        source: original.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        width: orig.w,
        height: orig.h,
        ops: ops.to_vec(),
    }
    .to_json()?;
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let written = crate::save::write_atomic(folder, &name(&ann), &png)?;
    crate::save::write_atomic(folder, &name(&proj), project.as_bytes())?;
    Ok(Some(written))
}

/// A capture and its saved edits, read off the UI thread.
struct Loaded {
    img: Image,
    ops: Vec<Op>,
    note: Option<String>,
}

fn load(path: &Path) -> Result<Loaded, String> {
    let (px, w, h, _) = crate::share::read_bgra(path)?;
    let img = Image { px, w, h };
    let mut note = None;
    let ops = match std::fs::read_to_string(project_path(path)) {
        Ok(s) => match Project::from_json(&s) {
            Ok(p) if (p.width, p.height) == (w, h) => p.ops,
            Ok(_) => {
                note = Some("The saved edits were made for a different version of this image and were not restored.".to_string());
                Vec::new()
            }
            Err(e) => {
                note = Some(e);
                Vec::new()
            }
        },
        Err(_) => Vec::new(),
    };
    Ok(Loaded { img, ops, note })
}

// -------------------------------------------------------------------------------------------------------------------
// Tools and hits.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tool {
    Select,
    Crop,
    Arrow,
    Line,
    Rectangle,
    Ellipse,
    Text,
    Step,
    Highlight,
    Blur,
    Redact,
}

const GROUPS: [&[Tool]; 3] = [
    &[Tool::Select, Tool::Crop],
    &[Tool::Arrow, Tool::Line, Tool::Rectangle, Tool::Ellipse, Tool::Text, Tool::Step, Tool::Highlight],
    &[Tool::Blur, Tool::Redact],
];

impl Tool {
    fn label(self, compact: bool) -> &'static str {
        match self {
            Tool::Select => "Select",
            Tool::Crop => "Crop",
            Tool::Arrow => "Arrow",
            Tool::Line => "Line",
            Tool::Rectangle if compact => "Rect",
            Tool::Rectangle => "Rectangle",
            Tool::Ellipse => "Ellipse",
            Tool::Text => "Text",
            Tool::Step => "Step",
            Tool::Highlight => "Highlight",
            Tool::Blur => "Blur",
            Tool::Redact => "Redact",
        }
    }

    /// The letter that picks the tool.
    fn key(self) -> u8 {
        match self {
            Tool::Select => b'V',
            Tool::Crop => b'C',
            Tool::Arrow => b'A',
            Tool::Line => b'L',
            Tool::Rectangle => b'R',
            Tool::Ellipse => b'E',
            Tool::Text => b'T',
            Tool::Step => b'S',
            Tool::Highlight => b'H',
            Tool::Blur => b'B',
            Tool::Redact => b'X',
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Tool::Select => "Click an annotation to select it. Double-click text to edit it.",
            Tool::Crop => "Drag to choose the area to keep, then Apply crop or press Enter.",
            Tool::Arrow => "Drag from the tail to the point. Shift keeps 45 degree angles.",
            Tool::Line => "Drag to draw. Shift keeps 45 degree angles.",
            Tool::Rectangle => "Drag to draw. Shift draws a square.",
            Tool::Ellipse => "Drag to draw. Shift draws a circle.",
            Tool::Text => "Click to type. Enter finishes, Shift+Enter starts a new line.",
            Tool::Step => "Click to place the next number.",
            Tool::Highlight => "Drag over what matters.",
            Tool::Blur => "Drag over an area to blur it. Blur can leave text guessable: use Redact for private details.",
            Tool::Redact => "Drag over private details. The saved copy has solid colour there; the original is kept.",
        }
    }

    fn draws(self) -> bool {
        !matches!(self, Tool::Select | Tool::Crop)
    }
}

/// Which style controls the context row shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ctl {
    ColorStroke,
    ColorSize,
    Size,
    Marker,
    RedactColor,
    Crop,
    Nothing,
}

fn ctl_for_tool(t: Tool) -> Ctl {
    match t {
        Tool::Arrow | Tool::Line | Tool::Rectangle | Tool::Ellipse => Ctl::ColorStroke,
        Tool::Text => Ctl::ColorSize,
        Tool::Step => Ctl::Size,
        Tool::Highlight => Ctl::Marker,
        Tool::Redact => Ctl::RedactColor,
        Tool::Crop => Ctl::Crop,
        Tool::Select | Tool::Blur => Ctl::Nothing,
    }
}

fn ctl_for_shape(s: &Shape) -> Ctl {
    match s {
        Shape::Arrow { .. } | Shape::Line { .. } | Shape::Rectangle { .. } | Shape::Ellipse { .. } => Ctl::ColorStroke,
        Shape::Text { .. } => Ctl::ColorSize,
        Shape::Step { .. } => Ctl::Size,
        Shape::Highlight { .. } => Ctl::Marker,
        Shape::Redact { .. } => Ctl::RedactColor,
        Shape::Blur { .. } => Ctl::Nothing,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum H {
    Tool(Tool),
    Color(usize),
    Stroke(usize),
    Size(usize),
    Marker(usize),
    RedactColor(usize),
    Undo,
    Redo,
    Suggest,
    Copy,
    Save,
    ApplyCrop,
    RotateLeft,
    RotateRight,
    Scale(u32),
    RedactAll,
    IgnoreAll,
    SugRedact(usize),
    SugIgnore(usize),
    Canvas,
    Modal,
    PromptSave,
    PromptDiscard,
    PromptCancel,
}

impl H {
    fn focusable(&self) -> bool {
        !matches!(self, H::Canvas | H::Modal)
    }

    fn in_prompt(&self) -> bool {
        matches!(self, H::PromptSave | H::PromptDiscard | H::PromptCancel)
    }
}

// -------------------------------------------------------------------------------------------------------------------
// State.

/// What a held mouse button is doing on the canvas.
#[derive(Clone, Debug, PartialEq)]
enum Drag {
    None,
    Pan { from: POINT, pan0: (f64, f64) },
    Create { start: Pt, now: Pt },
    Stroke { points: Vec<Pt> },
    Move { id: u32, start: Pt, now: Pt },
    Handle { id: u32, idx: usize, now: Pt },
    CropNew { start: Pt },
    CropHandle { idx: usize, orig: Bx },
    CropMove { start: Pt, orig: Bx },
}

/// Text being typed on the canvas.
#[derive(Clone, Debug)]
struct TextEdit {
    /// The annotation being edited, or `None` for new text.
    id: Option<u32>,
    at: Pt,
    text: String,
    /// Byte offset of the caret in `text`.
    caret: usize,
    color: Rgb,
    size: f32,
}

impl TextEdit {
    fn shape(&self) -> Shape {
        Shape::Text { at: self.at, text: self.text.clone(), color: self.color, size: self.size }
    }
}

/// A possible private detail found by OCR, waiting for the user's choice.
#[derive(Clone, Debug)]
struct Sug {
    kind: String,
    rect: Bx,
}

struct State {
    hwnd: HWND,
    fonts: Fonts,
    path: PathBuf,
    orig: Option<Image>,
    has_alpha: bool,
    load_error: Option<String>,
    hist: History,
    doc: Doc,
    version: u64,
    base: Option<(Vec<eo::Transform>, Image)>,
    under: Option<((u64, Option<u32>), Image)>,
    work: Option<Image>,
    view: Option<Dib>,
    view_dirty: bool,
    tool: Tool,
    color: usize,
    stroke: usize,
    size: usize,
    marker: usize,
    redact_color: usize,
    selected: Option<u32>,
    drag: Drag,
    shift: bool,
    edit: Option<TextEdit>,
    caret_on: bool,
    surrogate: Option<u16>,
    crop: Option<Bx>,
    zoom: Option<f64>,
    pan: (f64, f64),
    space: bool,
    mouse: POINT,
    tracking: bool,
    hits: Hits<H>,
    press: Option<H>,
    toast: Option<String>,
    suggestions: Vec<Sug>,
    scanning: bool,
    scan_transforms: Vec<eo::Transform>,
    prompt: bool,
}

thread_local! {
    static EDITORS: RefCell<HashMap<isize, State>> = RefCell::new(HashMap::new());
}

fn key_of(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

/// Runs `f` on the editor state of `hwnd`. `None` when there is none or it is already in use (a message sent while
/// another one is being handled).
fn with<R>(hwnd: HWND, f: impl FnOnce(&mut State) -> R) -> Option<R> {
    EDITORS.with(|m| {
        let mut m = m.try_borrow_mut().ok()?;
        m.get_mut(&key_of(hwnd)).map(f)
    })
}

fn redraw(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

impl State {
    fn px(&self, v: i32) -> i32 {
        self.fonts.px(v)
    }

    fn client(&self) -> RECT {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut r);
        }
        r
    }

    fn canvas(&self) -> RECT {
        let c = self.client();
        ui::rect(0, self.px(TOOLBAR_H) + self.px(CONTEXT_H), c.right, (c.bottom - self.px(STATUS_H)).max(0))
    }

    fn style_color(&self) -> Rgb {
        Rgb::from_colorref(PALETTE[self.color])
    }

    fn fit_scale(&self) -> f64 {
        let c = self.canvas();
        let m = self.px(24) as f64;
        let (iw, ih) = (self.doc.width.max(1) as f64, self.doc.height.max(1) as f64);
        let (cw, ch) = ((c.right - c.left) as f64 - 2.0 * m, (c.bottom - c.top) as f64 - 2.0 * m);
        (cw / iw).min(ch / ih).clamp(0.02, 1.0)
    }

    fn view(&self) -> View {
        let c = self.canvas();
        let (iw, ih) = (self.doc.width as f64, self.doc.height as f64);
        let s = self.zoom.unwrap_or_else(|| self.fit_scale());
        let (px, py) = if self.zoom.is_some() { self.pan } else { (0.0, 0.0) };
        View {
            s,
            ox: c.left as f64 + ((c.right - c.left) as f64 - iw * s) / 2.0 + px,
            oy: c.top as f64 + ((c.bottom - c.top) as f64 - ih * s) / 2.0 + py,
        }
    }

    /// Records one undo step and rebuilds the document.
    fn push(&mut self, ops: Vec<Op>) {
        self.hist.push(ops);
        self.refresh();
    }

    fn refresh(&mut self) {
        let (w, h) = self.orig.as_ref().map(|o| (o.w, o.h)).unwrap_or((1, 1));
        let before = self.doc.transforms.clone();
        self.doc = Doc::replay(w, h, &self.hist.ops());
        self.version += 1;
        self.view_dirty = true;
        if self.selected.and_then(|id| self.doc.get(id)).is_none() {
            self.selected = None;
        }
        if self.doc.transforms != before {
            self.suggestions.clear();
            self.crop = None;
        }
    }

    /// The annotation being drawn, moved or typed, and the id it replaces.
    fn live(&self) -> Option<(Option<u32>, Shape)> {
        if let Some(e) = &self.edit {
            return Some((e.id, e.shape()));
        }
        match &self.drag {
            Drag::Create { start, now } => Some((None, self.new_shape(*start, *now))),
            Drag::Stroke { points } => {
                Some((None, Shape::Highlight { points: points.clone(), color: Rgb::from_colorref(gdi::STATUS_BLOCKED), width: MARKERS[self.marker] }))
            }
            Drag::Move { id, start, now } => self.doc.get(*id).map(|s| (Some(*id), s.translate(now.x - start.x, now.y - start.y))),
            Drag::Handle { id, idx, now } => self.doc.get(*id).map(|s| (Some(*id), s.drag_handle(*idx, *now, self.shift))),
            _ => None,
        }
    }

    /// The shape the current tool draws for a drag from `a` to `b`.
    fn new_shape(&self, a: Pt, b: Pt) -> Shape {
        let color = self.style_color();
        let width = STROKES[self.stroke];
        let ln = if self.shift { eo::snap45(a, b) } else { b };
        let bx = Bx::new(a, if self.shift { eo::square(a, b) } else { b });
        match self.tool {
            Tool::Arrow => Shape::Arrow { from: a, to: ln, color, width },
            Tool::Line => Shape::Line { from: a, to: ln, color, width },
            Tool::Ellipse => Shape::Ellipse { rect: bx, color, width },
            Tool::Blur => Shape::Blur { rect: bx },
            Tool::Redact => Shape::Redact { rect: bx, color: Rgb::from_colorref(REDACT_COLORS[self.redact_color]) },
            _ => Shape::Rectangle { rect: bx, color, width },
        }
    }

    fn controls(&self) -> Ctl {
        if self.edit.is_some() {
            return Ctl::ColorSize;
        }
        if let Some(s) = self.selected.and_then(|id| self.doc.get(id)) {
            return ctl_for_shape(s);
        }
        ctl_for_tool(self.tool)
    }

    fn selected_shape(&self) -> Option<Shape> {
        if let Some(e) = &self.edit {
            return Some(e.shape());
        }
        self.selected.and_then(|id| self.doc.get(id)).cloned()
    }
}

/// Screen placement of the image: screen = image * s + origin.
#[derive(Clone, Copy, Debug)]
struct View {
    s: f64,
    ox: f64,
    oy: f64,
}

impl View {
    fn img(&self, p: POINT) -> Pt {
        pt(((p.x as f64 - self.ox) / self.s) as f32, ((p.y as f64 - self.oy) / self.s) as f32)
    }

    fn scr(&self, p: Pt) -> POINT {
        POINT { x: (p.x as f64 * self.s + self.ox).round() as i32, y: (p.y as f64 * self.s + self.oy).round() as i32 }
    }

    fn scr_box(&self, b: &Bx) -> RECT {
        let a = self.scr(pt(b.x0, b.y0));
        let c = self.scr(pt(b.x1, b.y1));
        ui::rect(a.x, a.y, c.x, c.y)
    }
}

// -------------------------------------------------------------------------------------------------------------------
// Opening.

/// Opens the editor window for a capture and returns immediately; the image loads on a worker thread. A capture
/// that is already open is brought to the front. Opening an `(annotated)` export opens its original.
pub fn open(path: &Path) {
    let path = original_of(path);
    let existing = EDITORS.with(|m| m.try_borrow().ok().and_then(|m| m.values().find(|st| st.path == path).map(|st| st.hwnd)));
    if let Some(hwnd) = existing {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        return;
    }
    let _ = create_window(&path, true);
}

fn create_window(path: &Path, visible: bool) -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: crate::load_icon(32),
            hIconSm: crate::load_icon(16),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // Fails harmlessly when the class is already registered.
        RegisterClassExW(&class);
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let title = HSTRING::from(format!("{name} - KELVRA Capture"));
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            &title,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            860,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The editor could not open: {e}"))?;
        ui::dark_title_bar(hwnd);

        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi > 0 { dpi as f64 / 96.0 } else { 1.0 };
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let work = mi.rcWork;
            let ww = ((1320.0 * scale) as i32).min(work.right - work.left);
            let wh = ((880.0 * scale) as i32).min(work.bottom - work.top);
            let x = work.left + (work.right - work.left - ww) / 2;
            let y = work.top + (work.bottom - work.top - wh) / 2;
            let _ = SetWindowPos(hwnd, None, x, y, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
        }

        let state = State {
            hwnd,
            fonts: Fonts::new(scale),
            path: path.to_path_buf(),
            orig: None,
            has_alpha: false,
            load_error: None,
            hist: History::new(Vec::new()),
            doc: Doc::new(1, 1),
            version: 0,
            base: None,
            under: None,
            work: None,
            view: None,
            view_dirty: true,
            tool: Tool::Arrow,
            color: 1,
            stroke: 1,
            size: 1,
            marker: 1,
            redact_color: 0,
            selected: None,
            drag: Drag::None,
            shift: false,
            edit: None,
            caret_on: true,
            surrogate: None,
            crop: None,
            zoom: None,
            pan: (0.0, 0.0),
            space: false,
            mouse: POINT::default(),
            tracking: false,
            hits: Hits::default(),
            press: None,
            toast: None,
            suggestions: Vec::new(),
            scanning: false,
            scan_transforms: Vec::new(),
            prompt: false,
        };
        EDITORS.with(|m| {
            if let Ok(mut m) = m.try_borrow_mut() {
                m.insert(key_of(hwnd), state);
            }
        });

        let target = hwnd.0 as isize;
        let p = path.to_path_buf();
        std::thread::spawn(move || {
            let result = Box::new(load(&p));
            post(target, WM_APP_LOADED, result);
        });

        if visible {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(hwnd)
    }
}

/// Posts a boxed value to a window; frees it when the window is gone.
fn post<T>(hwnd: isize, msg: u32, value: Box<T>) {
    let raw = Box::into_raw(value);
    let ok = unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(0), LPARAM(raw as isize)) }.is_ok();
    if !ok {
        drop(unsafe { Box::from_raw(raw) });
    }
}

fn loaded(st: &mut State, result: Result<Loaded, String>) {
    match result {
        Ok(l) => {
            st.has_alpha = l.img.has_alpha();
            st.hist = History::new(l.ops);
            st.orig = Some(l.img);
            st.refresh();
            if let Some(n) = l.note {
                show_toast(st, n);
            }
        }
        Err(e) => st.load_error = Some(e),
    }
    st.view_dirty = true;
}

fn show_toast(st: &mut State, msg: impl Into<String>) {
    st.toast = Some(msg.into());
    unsafe {
        SetTimer(Some(st.hwnd), TIMER_TOAST, 3600, None);
    }
}

// -------------------------------------------------------------------------------------------------------------------
// The rendered view.

/// Brings the image-sized view bitmap up to date with the document and the live annotation.
fn ensure_view(st: &mut State) {
    if !st.view_dirty && st.view.is_some() {
        return;
    }
    let Some(orig) = st.orig.as_ref() else { return };
    if st.base.as_ref().map(|(t, _)| t != &st.doc.transforms).unwrap_or(true) {
        st.base = Some((st.doc.transforms.clone(), eo::apply_transforms(orig, &st.doc.transforms)));
        st.under = None;
    }
    let live = st.live();
    let skip = live.as_ref().and_then(|l| l.0);
    let key = (st.version, skip);
    if st.under.as_ref().map(|(k, _)| *k != key).unwrap_or(true) {
        let Some((_, base)) = st.base.as_ref() else { return };
        let mut img = base.clone();
        eo::draw_items(&mut img, &st.doc, skip);
        st.under = Some((key, img));
    }
    let Some((_, under)) = st.under.as_ref() else { return };
    let (w, h) = (under.w as i32, under.h as i32);
    if st.view.as_ref().map(|d| (d.width, d.height) != (w, h)).unwrap_or(true) {
        st.view = Dib::new(w, h);
    }
    let shown: &Image = match live {
        Some((id, shape)) => {
            let work = st.work.get_or_insert_with(|| under.clone());
            if work.px.len() == under.px.len() {
                work.px.copy_from_slice(&under.px);
                work.w = under.w;
                work.h = under.h;
            } else {
                *work = under.clone();
            }
            let number = id.and_then(|i| st.doc.step_number(i)).unwrap_or_else(|| st.doc.next_step());
            eo::draw_shape(work, &shape, number);
            work
        }
        None => under,
    };
    if let Some(view) = st.view.as_ref() {
        present(shown, view, st.has_alpha);
    }
    st.view_dirty = false;
}

/// Copies `img` into `dib`; transparent images are shown over the elevated surface colour.
fn present(img: &Image, dib: &Dib, has_alpha: bool) {
    let len = img.px.len().min(dib.width as usize * dib.height as usize * 4);
    let dst = unsafe { std::slice::from_raw_parts_mut(dib.bits, len) };
    if !has_alpha {
        dst.copy_from_slice(&img.px[..len]);
        return;
    }
    let bg = [0x2Au32, 0x2D, 0x2E];
    for (d, s) in dst.chunks_exact_mut(4).zip(img.px.chunks_exact(4)) {
        let a = s[3] as u32;
        for c in 0..3 {
            d[c] = ((s[c] as u32 * a + bg[c] * (255 - a) + 127) / 255) as u8;
        }
        d[3] = 255;
    }
}

// -------------------------------------------------------------------------------------------------------------------
// Painting.

fn paint(st: &mut State, dc: HDC) {
    let cr = st.client();
    let (w, h) = (cr.right, cr.bottom);
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(back) = Dib::new(w, h) else { return };
    let b = back.dc;
    st.hits.clear();
    gdi::fill(b, cr, gdi::BG_CANVAS);
    let canvas = st.canvas();
    st.hits.push(canvas, H::Canvas);
    paint_canvas(st, b, canvas);
    paint_toolbar(st, b, w);
    paint_status(st, b, ui::rect(0, canvas.bottom, w, h));
    if let Some(msg) = st.toast.clone() {
        ui::toast(&st.fonts, b, canvas, &msg);
    }
    if st.prompt {
        paint_prompt(st, b, cr);
    }
    unsafe {
        let _ = BitBlt(dc, 0, 0, w, h, Some(b), 0, 0, SRCCOPY);
    }
}

fn paint_canvas(st: &mut State, dc: HDC, canvas: RECT) {
    if let Some(err) = st.load_error.clone() {
        let f = &st.fonts;
        let cy = (canvas.top + canvas.bottom) / 2;
        let r = ui::rect(canvas.left + f.px(40), cy - f.px(40), canvas.right - f.px(40), cy - f.px(12));
        gdi::text(dc, "This capture could not be opened.", r, gdi::TEXT, f.body_b, ui::CENTER);
        let r2 = ui::rect(canvas.left + f.px(40), cy - f.px(4), canvas.right - f.px(40), cy + f.px(60));
        gdi::text(dc, &err, r2, gdi::TEXT_2, f.body, DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_WORDBREAK.0 | DT_NOPREFIX.0));
        return;
    }
    if st.orig.is_none() {
        gdi::text(dc, "Opening the capture", canvas, gdi::TEXT_2, st.fonts.body, ui::CENTER);
        return;
    }
    ensure_view(st);
    let v = st.view();
    if let Some(view) = st.view.as_ref() {
        blit_view(dc, view, &v, canvas);
    }
    unsafe {
        let _ = IntersectClipRect(dc, canvas.left, canvas.top, canvas.right, canvas.bottom);
    }
    paint_selection(st, dc, &v);
    if st.tool == Tool::Crop {
        paint_crop(st, dc, &v, canvas);
    }
    paint_edit(st, dc, &v);
    unsafe {
        let _ = SelectClipRgn(dc, None);
    }
    paint_suggestions(st, dc, &v, canvas);
}

/// Draws the visible part of the view bitmap: nearest-neighbour when zoomed in, halftone when zoomed out.
fn blit_view(dc: HDC, dib: &Dib, v: &View, canvas: RECT) {
    let (iw, ih) = (dib.width as f64, dib.height as f64);
    let sx0 = ((canvas.left as f64 - v.ox) / v.s).floor().clamp(0.0, iw);
    let sy0 = ((canvas.top as f64 - v.oy) / v.s).floor().clamp(0.0, ih);
    let sx1 = ((canvas.right as f64 - v.ox) / v.s).ceil().clamp(0.0, iw);
    let sy1 = ((canvas.bottom as f64 - v.oy) / v.s).ceil().clamp(0.0, ih);
    if sx1 <= sx0 || sy1 <= sy0 {
        return;
    }
    let dl = (v.ox + sx0 * v.s).round() as i32;
    let dt = (v.oy + sy0 * v.s).round() as i32;
    let dr = (v.ox + sx1 * v.s).round() as i32;
    let db = (v.oy + sy1 * v.s).round() as i32;
    unsafe {
        let _ = IntersectClipRect(dc, canvas.left, canvas.top, canvas.right, canvas.bottom);
        SetStretchBltMode(dc, if v.s >= 1.0 { COLORONCOLOR } else { HALFTONE });
        let _ = SetBrushOrgEx(dc, 0, 0, None);
        let _ = StretchBlt(dc, dl, dt, dr - dl, db - dt, Some(dib.dc), sx0 as i32, sy0 as i32, (sx1 - sx0) as i32, (sy1 - sy0) as i32, SRCCOPY);
        let _ = SelectClipRgn(dc, None);
    }
}

/// A dashed rectangle outline, `t` pixels thick.
fn dashed(dc: HDC, r: RECT, color: COLORREF, t: i32, dash: i32) {
    let dash = dash.max(2);
    let mut x = r.left;
    while x < r.right {
        let e = (x + dash).min(r.right);
        gdi::fill(dc, ui::rect(x, r.top, e, r.top + t), color);
        gdi::fill(dc, ui::rect(x, r.bottom - t, e, r.bottom), color);
        x += dash * 2;
    }
    let mut y = r.top;
    while y < r.bottom {
        let e = (y + dash).min(r.bottom);
        gdi::fill(dc, ui::rect(r.left, y, r.left + t, e), color);
        gdi::fill(dc, ui::rect(r.right - t, y, r.right, e), color);
        y += dash * 2;
    }
}

fn handle_rect(st: &State, p: POINT) -> RECT {
    let s = st.px(5);
    ui::rect(p.x - s, p.y - s, p.x + s, p.y + s)
}

fn draw_handle(st: &State, dc: HDC, p: POINT) {
    let r = handle_rect(st, p);
    gdi::fill(dc, r, gdi::TEXT);
    gdi::outline(dc, r, gdi::BG_PANEL, 1);
}

fn paint_selection(st: &State, dc: HDC, v: &View) {
    if st.edit.is_some() {
        return;
    }
    let shape = match (&st.drag, st.live()) {
        (Drag::Move { .. } | Drag::Handle { .. }, Some((_, s))) => s,
        _ => match st.selected.and_then(|id| st.doc.get(id)) {
            Some(s) => s.clone(),
            None => return,
        },
    };
    let handles = shape.handles();
    if handles.is_empty() || shape.box_of().is_some() {
        let g = st.px(4);
        let r = v.scr_box(&shape.bounds());
        dashed(dc, ui::rect(r.left - g, r.top - g, r.right + g, r.bottom + g), gdi::TEXT_2, 1, st.px(4));
    }
    for p in handles {
        draw_handle(st, dc, v.scr(p));
    }
}

fn paint_crop(st: &State, dc: HDC, v: &View, canvas: RECT) {
    let Some(c) = st.crop else { return };
    let r = v.scr_box(&c);
    let parts = [
        ui::rect(canvas.left, canvas.top, canvas.right, r.top),
        ui::rect(canvas.left, r.bottom, canvas.right, canvas.bottom),
        ui::rect(canvas.left, r.top, r.left, r.bottom),
        ui::rect(r.right, r.top, canvas.right, r.bottom),
    ];
    for p in parts {
        if p.right > p.left && p.bottom > p.top {
            ui::dim(dc, p, 170);
        }
    }
    gdi::outline(dc, r, gdi::TEXT, 1);
    for p in eo::box_handles(&c) {
        draw_handle(st, dc, v.scr(p));
    }
}

fn paint_edit(st: &State, dc: HDC, v: &View) {
    let Some(e) = &st.edit else { return };
    let (tw, th) = eo::text_extent(&e.text, e.size);
    let b = Bx { x0: e.at.x, y0: e.at.y, x1: e.at.x + tw.max(e.size * 0.6), y1: e.at.y + th };
    let r = v.scr_box(&b);
    let g = st.px(6);
    dashed(dc, ui::rect(r.left - g, r.top - g, r.right + g, r.bottom + g), gdi::TEXT_2, 1, st.px(4));
    if st.caret_on {
        let (cx, cy, lh) = eo::caret_pos(&e.text, e.size, e.caret);
        let top = v.scr(pt(e.at.x + cx, e.at.y + cy));
        let bottom = v.scr(pt(e.at.x + cx, e.at.y + cy + lh));
        let cw = st.px(2).max(1);
        gdi::fill(dc, ui::rect(top.x, top.y, top.x + cw, bottom.y.max(top.y + 1)), e.color.colorref());
    }
}

fn paint_suggestions(st: &mut State, dc: HDC, v: &View, canvas: RECT) {
    let list = st.suggestions.clone();
    for (i, s) in list.iter().enumerate() {
        let r = v.scr_box(&s.rect);
        let g = st.px(2);
        dashed(dc, ui::rect(r.left - g, r.top - g, r.right + g, r.bottom + g), gdi::STATUS_BLOCKED, st.px(2).max(2), st.px(5));
        // The choice for this suggestion, above it (below when there is no room).
        let f = &st.fonts;
        let (lw, _) = gdi::measure(dc, &s.kind, f.small_b);
        let chip_h = f.px(30);
        let pad = f.px(4);
        let panel_h = chip_h + pad * 2;
        let mut y = r.top - g - f.px(6) - panel_h;
        if y < canvas.top + f.px(4) {
            y = r.bottom + g + f.px(6);
        }
        let redact_w = gdi::measure(dc, "Redact", f.small).0 + f.px(24);
        let ignore_w = gdi::measure(dc, "Ignore", f.small).0 + f.px(24);
        let panel_w = f.px(12) + lw + f.px(10) + redact_w + f.px(4) + ignore_w + pad;
        let x = r.left.clamp(canvas.left + f.px(4), (canvas.right - panel_w - f.px(4)).max(canvas.left));
        let panel = ui::rect(x, y, x + panel_w, y + panel_h);
        gdi::rounded(dc, panel, gdi::BG_ELEVATED, gdi::BG_ELEVATED, f.px(10));
        gdi::text(dc, &s.kind, ui::rect(x + f.px(12), y, x + f.px(12) + lw + 2, y + panel_h), gdi::TEXT, f.small_b, ui::LEFT);
        let cx = x + f.px(12) + lw + f.px(10);
        let used = ui::chip(&st.fonts, dc, &mut st.hits, cx, y + pad, "Redact", H::SugRedact(i), false);
        ui::chip(&st.fonts, dc, &mut st.hits, cx + used + st.fonts.px(4), y + pad, "Ignore", H::SugIgnore(i), false);
    }
}

fn separator(st: &State, dc: HDC, x: i32, cy: i32) {
    let h = st.px(10);
    gdi::fill(dc, ui::rect(x, cy - h, x + 1, cy + h), gdi::LINE);
}

fn chip_w(st: &State, dc: HDC, label: &str) -> i32 {
    gdi::measure(dc, label, st.fonts.small_b).0 + st.px(24)
}

fn paint_toolbar(st: &mut State, dc: HDC, w: i32) {
    let th = st.px(TOOLBAR_H);
    let ch = st.px(CONTEXT_H);
    gdi::fill(dc, ui::rect(0, 0, w, th + ch), gdi::BG_SIDEBAR);
    gdi::fill(dc, ui::rect(0, th + ch - 1, w, th + ch), gdi::LINE);
    let loaded = st.orig.is_some();

    // Right side first, so the tools know how much room they have.
    let gap = st.px(8);
    let suggest = if st.scanning { "Scanning" } else { "Suggest redactions" };
    let actions_w = ui::button_width(&st.fonts, dc, "Save", Kind::Primary)
        + ui::button_width(&st.fonts, dc, "Copy", Kind::Secondary)
        + ui::button_width(&st.fonts, dc, suggest, Kind::Secondary)
        + ui::button_width(&st.fonts, dc, "Redo", Kind::Ghost)
        + ui::button_width(&st.fonts, dc, "Undo", Kind::Ghost)
        + gap * 4
        + st.px(16) * 2;
    let tools_w = |compact: bool| -> i32 {
        GROUPS.iter().flat_map(|g| g.iter()).map(|t| chip_w(st, dc, t.label(compact)) + st.px(4)).sum::<i32>() + st.px(21) * 2 + st.px(16)
    };
    let compact = tools_w(false) + actions_w > w;
    let short_suggest = compact && tools_w(true) + actions_w > w;
    let suggest = if st.scanning { "Scanning" } else if short_suggest { "Suggest" } else { "Suggest redactions" };

    let by = (th - st.px(36)) / 2;
    let mut right = w - st.px(16);
    right -= ui::button_state(&st.fonts, dc, &mut st.hits, right, by, "Save", H::Save, Kind::Primary, true, loaded) + gap;
    right -= ui::button_state(&st.fonts, dc, &mut st.hits, right, by, "Copy", H::Copy, Kind::Secondary, true, loaded) + gap;
    right -= ui::button_state(&st.fonts, dc, &mut st.hits, right, by, suggest, H::Suggest, Kind::Secondary, true, loaded && !st.scanning) + gap;
    let can_redo = st.hist.can_redo();
    let can_undo = st.hist.can_undo();
    right -= ui::button_state(&st.fonts, dc, &mut st.hits, right, by, "Redo", H::Redo, Kind::Ghost, true, can_redo) + gap / 2;
    ui::button_state(&st.fonts, dc, &mut st.hits, right, by, "Undo", H::Undo, Kind::Ghost, true, can_undo);

    let cy = th / 2;
    let chip_y = cy - st.px(15);
    let mut x = st.px(16);
    for (gi, group) in GROUPS.iter().enumerate() {
        if gi > 0 {
            x += st.px(10);
            separator(st, dc, x, cy);
            x += st.px(11);
        }
        for t in group.iter() {
            x += ui::chip(&st.fonts, dc, &mut st.hits, x, chip_y, t.label(compact), H::Tool(*t), st.tool == *t) + st.px(4);
        }
    }

    // Context row: suggestions, the controls the current tool or selection uses, then a hint.
    let ccy = th + ch / 2;
    let cy0 = ccy - st.px(15);
    let mut x = st.px(16);
    if !st.suggestions.is_empty() {
        let n = st.suggestions.len();
        let label = if n == 1 { "1 possible private detail".to_string() } else { format!("{n} possible private details") };
        let (lw, _) = gdi::measure(dc, &label, st.fonts.small_b);
        gdi::text(dc, &label, ui::rect(x, ccy - st.px(10), x + lw + 2, ccy + st.px(10)), gdi::TEXT, st.fonts.small_b, ui::LEFT);
        x += lw + st.px(12);
        x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, "Redact all", H::RedactAll, false) + st.px(4);
        x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, "Ignore all", H::IgnoreAll, false) + st.px(10);
        separator(st, dc, x, ccy);
        x += st.px(11);
    }
    let sel = st.selected_shape();
    match st.controls() {
        Ctl::ColorStroke | Ctl::ColorSize => {
            let on = sel.as_ref().and_then(|s| s.color()).and_then(|c| PALETTE.iter().position(|p| Rgb::from_colorref(*p) == c)).or(if sel.is_none() { Some(st.color) } else { None });
            for (i, c) in PALETTE.iter().enumerate() {
                x += swatch(st, dc, x, ccy, *c, on == Some(i), H::Color(i)) + st.px(2);
            }
            x += st.px(8);
            separator(st, dc, x, ccy);
            x += st.px(9);
            if st.controls() == Ctl::ColorStroke {
                let width = match &sel {
                    Some(Shape::Arrow { width, .. } | Shape::Line { width, .. } | Shape::Rectangle { width, .. } | Shape::Ellipse { width, .. }) => Some(*width),
                    _ => None,
                };
                let on = match width {
                    Some(wd) => STROKES.iter().position(|s| (s - wd).abs() < 0.01),
                    None => Some(st.stroke),
                };
                for (i, label) in STROKE_LABELS.iter().enumerate() {
                    x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, label, H::Stroke(i), on == Some(i)) + st.px(4);
                }
            } else {
                x = size_chips(st, dc, x, cy0, &sel);
            }
        }
        Ctl::Size => x = size_chips(st, dc, x, cy0, &sel),
        Ctl::Marker => {
            let on = match &sel {
                Some(Shape::Highlight { width, .. }) => MARKERS.iter().position(|m| (m - width).abs() < 0.01),
                _ => Some(st.marker),
            };
            for (i, label) in MARKER_LABELS.iter().enumerate() {
                x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, label, H::Marker(i), on == Some(i)) + st.px(4);
            }
        }
        Ctl::RedactColor => {
            let on = match &sel {
                Some(Shape::Redact { color, .. }) => REDACT_COLORS.iter().position(|c| Rgb::from_colorref(*c) == *color),
                _ => Some(st.redact_color),
            };
            for (i, c) in REDACT_COLORS.iter().enumerate() {
                x += swatch(st, dc, x, ccy, *c, on == Some(i), H::RedactColor(i)) + st.px(2);
            }
        }
        Ctl::Crop => {
            if st.crop.is_some() {
                x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, "Apply crop", H::ApplyCrop, false) + st.px(10);
                separator(st, dc, x, ccy);
                x += st.px(11);
            }
            x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, "Rotate left", H::RotateLeft, false) + st.px(4);
            x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, "Rotate right", H::RotateRight, false) + st.px(10);
            separator(st, dc, x, ccy);
            x += st.px(11);
            x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, "50% size", H::Scale(50), false) + st.px(4);
            x += ui::chip(&st.fonts, dc, &mut st.hits, x, cy0, "75% size", H::Scale(75), false) + st.px(4);
        }
        Ctl::Nothing => {}
    }
    let hint = if st.edit.is_some() {
        Tool::Text.hint()
    } else if st.selected.is_some() && st.drag == Drag::None {
        "Drag to move, drag a handle to resize. Delete removes it, Esc deselects."
    } else {
        st.tool.hint()
    };
    let hx = x + st.px(12);
    if hx < w - st.px(16) {
        gdi::text(dc, hint, ui::rect(hx, ccy - st.px(10), w - st.px(16), ccy + st.px(10)), gdi::TEXT_2, st.fonts.small, ui::LEFT);
    }
}

fn size_chips(st: &mut State, dc: HDC, mut x: i32, y: i32, sel: &Option<Shape>) -> i32 {
    let on = match sel {
        Some(Shape::Text { size, .. }) => SIZES.iter().position(|s| (s - size).abs() < 0.01),
        Some(Shape::Step { size, .. }) => SIZES.iter().position(|s| (s * STEP_SCALE - size).abs() < 0.01),
        _ => Some(st.size),
    };
    for (i, label) in SIZE_LABELS.iter().enumerate() {
        x += ui::chip(&st.fonts, dc, &mut st.hits, x, y, label, H::Size(i), on == Some(i)) + st.px(4);
    }
    x
}

/// A colour choice: a dot in a round tile, ringed when chosen. Returns its width.
fn swatch(st: &mut State, dc: HDC, x: i32, cy: i32, color: COLORREF, on: bool, h: H) -> i32 {
    let size = st.px(30);
    let r = ui::rect(x, cy - size / 2, x + size, cy + size / 2);
    if st.hits.hover == Some(h) {
        gdi::rounded(dc, r, gdi::BG_HOVER, gdi::BG_HOVER, size);
    }
    let d = st.px(18);
    let c = ui::rect(x + (size - d) / 2, cy - d / 2, x + (size - d) / 2 + d, cy - d / 2 + d);
    gdi::rounded(dc, c, color, color, d);
    let rgb = Rgb::from_colorref(color);
    if (rgb.0 as u32 + rgb.1 as u32 + rgb.2 as u32) < 150 {
        gdi::rounded_border(dc, c, gdi::BORDER, 1, d);
    }
    if on {
        let g = st.px(3);
        gdi::rounded_border(dc, ui::rect(c.left - g, c.top - g, c.right + g, c.bottom + g), gdi::TEXT, st.px(2).max(2), d + g * 2);
    }
    ui::focus_ring(&st.fonts, dc, &st.hits, r, h, size);
    st.hits.push(r, h);
    size
}

fn paint_status(st: &mut State, dc: HDC, r: RECT) {
    ui::bar(dc, r, false);
    let cy = (r.top + r.bottom) / 2;
    if st.orig.is_none() {
        return;
    }
    let zoom = (st.view().s * 100.0).round() as i64;
    let mut label = format!("{} x {} px    {}%", st.doc.width, st.doc.height, zoom);
    if st.tool == Tool::Crop {
        if let Some((x0, y0, x1, y1)) = st.crop.and_then(|c| eo::crop_pixels(&c, st.doc.width, st.doc.height)) {
            label.push_str(&format!("    Crop to {} x {} px", x1 - x0, y1 - y0));
        }
    }
    gdi::text(dc, &label, ui::rect(r.left + st.px(16), r.top, r.right - st.px(200), r.bottom), gdi::TEXT_2, st.fonts.small, ui::LEFT);
    if st.hist.dirty() || st.edit.is_some() {
        let lw = gdi::measure(dc, "Unsaved changes", st.fonts.small).0 + st.px(16);
        ui::status(&st.fonts, dc, r.right - st.px(16) - lw, cy, gdi::STATUS_BLOCKED, "Unsaved changes");
    }
}

fn paint_prompt(st: &mut State, dc: HDC, client: RECT) {
    ui::dim(dc, client, 180);
    st.hits.push(client, H::Modal);
    let (w, h) = (st.px(460), st.px(188));
    let (cx, cy) = (client.right / 2, client.bottom / 2);
    let r = ui::rect(cx - w / 2, cy - h / 2, cx + w / 2, cy + h / 2);
    // The sidebar surface, so the raised Discard button stands out from the panel.
    gdi::rounded(dc, r, gdi::BG_SIDEBAR, gdi::BG_SIDEBAR, st.px(12));
    let pad = st.px(24);
    gdi::text(dc, "Save your edits?", ui::rect(r.left + pad, r.top + pad, r.right - pad, r.top + pad + st.px(24)), gdi::TEXT, st.fonts.body_b, ui::LEFT);
    let body = "Save keeps the original as it is and writes an annotated copy next to it.";
    gdi::text(dc, body, ui::rect(r.left + pad, r.top + pad + st.px(34), r.right - pad, r.bottom - st.px(70)), gdi::TEXT_2, st.fonts.body, ui::WRAP);
    let by = r.bottom - pad - st.px(36);
    let mut right = r.right - pad;
    right -= ui::button(&st.fonts, dc, &mut st.hits, right, by, "Save", H::PromptSave, Kind::Primary, true) + st.px(8);
    right -= ui::button(&st.fonts, dc, &mut st.hits, right, by, "Discard", H::PromptDiscard, Kind::Secondary, true) + st.px(8);
    ui::button(&st.fonts, dc, &mut st.hits, right, by, "Cancel", H::PromptCancel, Kind::Ghost, true);
}

// -------------------------------------------------------------------------------------------------------------------
// Editing.

fn set_tool(st: &mut State, t: Tool) {
    commit_edit(st);
    st.drag = Drag::None;
    if t != Tool::Crop {
        st.crop = None;
    }
    if t != Tool::Select {
        st.selected = None;
    }
    st.tool = t;
    st.view_dirty = true;
}

fn begin_edit(st: &mut State, id: Option<u32>, at: Pt, text: String, color: Rgb, size: f32) {
    let caret = text.len();
    st.edit = Some(TextEdit { id, at, text, caret, color, size });
    st.selected = None;
    st.caret_on = true;
    st.view_dirty = true;
    unsafe {
        SetTimer(Some(st.hwnd), TIMER_CARET, 530, None);
    }
}

/// Ends text editing, recording what changed: new text, edited text, or removal of text emptied out.
fn commit_edit(st: &mut State) {
    let Some(e) = st.edit.take() else { return };
    unsafe {
        let _ = KillTimer(Some(st.hwnd), TIMER_CARET);
    }
    let empty = e.text.trim().is_empty();
    match e.id {
        None if !empty => {
            let id = st.hist.next_id();
            st.push(vec![Op::Add { id, shape: e.shape() }]);
            st.selected = Some(id);
        }
        Some(id) if empty => st.push(vec![Op::Remove { id }]),
        Some(id) => {
            if st.doc.get(id) != Some(&e.shape()) {
                st.push(vec![Op::Update { id, shape: e.shape() }]);
            }
            st.selected = Some(id);
        }
        None => {}
    }
    st.view_dirty = true;
}

fn edit_key(st: &mut State, vk: VIRTUAL_KEY, shift: bool) {
    let Some(e) = st.edit.as_mut() else { return };
    let prev = |s: &str, i: usize| s[..i].char_indices().next_back().map(|(j, _)| j).unwrap_or(0);
    let next = |s: &str, i: usize| s[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i);
    match vk {
        VK_LEFT => e.caret = prev(&e.text, e.caret),
        VK_RIGHT => e.caret = next(&e.text, e.caret),
        VK_HOME => e.caret = e.text[..e.caret].rfind('\n').map(|i| i + 1).unwrap_or(0),
        VK_END => e.caret = e.text[e.caret..].find('\n').map(|i| e.caret + i).unwrap_or(e.text.len()),
        VK_BACK => {
            if e.caret > 0 {
                let p = prev(&e.text, e.caret);
                e.text.replace_range(p..e.caret, "");
                e.caret = p;
            }
        }
        VK_DELETE => {
            let n = next(&e.text, e.caret);
            e.text.replace_range(e.caret..n, "");
        }
        VK_RETURN if shift => {
            e.text.insert(e.caret, '\n');
            e.caret += 1;
        }
        VK_RETURN | VK_ESCAPE => {
            commit_edit(st);
            return;
        }
        _ => return,
    }
    st.caret_on = true;
    st.view_dirty = true;
}

fn edit_char(st: &mut State, unit: u16) {
    if st.edit.is_none() {
        return;
    }
    let c = if (0xD800..0xDC00).contains(&unit) {
        st.surrogate = Some(unit);
        return;
    } else if (0xDC00..0xE000).contains(&unit) {
        match st.surrogate.take() {
            Some(hi) => char::decode_utf16([hi, unit]).next().and_then(|r| r.ok()),
            None => None,
        }
    } else {
        char::from_u32(unit as u32)
    };
    let Some(c) = c.filter(|c| !c.is_control()) else { return };
    if let Some(e) = st.edit.as_mut() {
        e.text.insert(e.caret, c);
        e.caret += c.len_utf8();
    }
    st.caret_on = true;
    st.view_dirty = true;
}

/// Applies a style choice to the current defaults and to the selected annotation (or the text being typed).
fn apply_style(st: &mut State, h: H) {
    let shape = st.selected.and_then(|id| st.doc.get(id).cloned());
    let changed = match h {
        H::Color(i) => {
            st.color = i;
            let c = Rgb::from_colorref(PALETTE[i]);
            if let Some(e) = st.edit.as_mut() {
                e.color = c;
            }
            shape.filter(|s| !matches!(s, Shape::Redact { .. })).map(|s| s.with_color(c))
        }
        H::Stroke(i) => {
            st.stroke = i;
            shape.filter(|s| ctl_for_shape(s) == Ctl::ColorStroke).map(|s| s.with_width(STROKES[i]))
        }
        H::Size(i) => {
            st.size = i;
            if let Some(e) = st.edit.as_mut() {
                e.size = SIZES[i];
            }
            match shape {
                Some(s @ Shape::Text { .. }) => Some(s.with_width(SIZES[i])),
                Some(s @ Shape::Step { .. }) => Some(s.with_width(SIZES[i] * STEP_SCALE)),
                _ => None,
            }
        }
        H::Marker(i) => {
            st.marker = i;
            shape.filter(|s| matches!(s, Shape::Highlight { .. })).map(|s| s.with_width(MARKERS[i]))
        }
        H::RedactColor(i) => {
            st.redact_color = i;
            shape.filter(|s| matches!(s, Shape::Redact { .. })).map(|s| s.with_color(Rgb::from_colorref(REDACT_COLORS[i])))
        }
        _ => None,
    };
    if let (Some(id), Some(new)) = (st.selected, changed) {
        if st.doc.get(id) != Some(&new) {
            st.push(vec![Op::Update { id, shape: new }]);
        }
    }
    st.view_dirty = true;
}

fn redact_shape(st: &State, rect: Bx) -> Shape {
    Shape::Redact { rect, color: Rgb::from_colorref(REDACT_COLORS[st.redact_color]) }
}

fn save(st: &mut State) -> Result<String, String> {
    commit_edit(st);
    let orig = st.orig.as_ref().ok_or("The capture is still opening.")?;
    let ops = st.hist.ops();
    let written = write_files(&st.path, orig, &ops, st.has_alpha)?;
    st.hist.mark_saved();
    Ok(match written {
        Some(p) => format!("Saved {}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()),
        None => "Saved. With no edits, the original is shared.".to_string(),
    })
}

fn copy(st: &mut State) -> Result<(), String> {
    commit_edit(st);
    let orig = st.orig.as_ref().ok_or("The capture is still opening.")?;
    let img = eo::render(orig, &st.doc);
    let png = crate::save::encode_png_alpha(&img.px, img.w, img.h, st.has_alpha)?;
    crate::share::copy_image(st.hwnd, &img.px, img.w, img.h, Some(&png))
}

fn start_scan(st: &mut State) {
    if st.scanning {
        return;
    }
    commit_edit(st);
    let Some(orig) = st.orig.as_ref() else { return };
    let img = eo::render(orig, &st.doc);
    st.scanning = true;
    st.scan_transforms = st.doc.transforms.clone();
    let target = st.hwnd.0 as isize;
    std::thread::spawn(move || {
        let result = crate::ocr::recognize(&img.px, img.w, img.h).map(|lines| {
            crate::ocr::sensitive(&lines)
                .into_iter()
                .map(|s| Sug {
                    kind: s.kind.to_string(),
                    rect: Bx::new(pt(s.rect.left as f32, s.rect.top as f32), pt(s.rect.right as f32, s.rect.bottom as f32)),
                })
                .collect::<Vec<Sug>>()
        });
        post(target, WM_APP_OCR, Box::new(result));
    });
}

fn scanned(st: &mut State, result: Result<Vec<Sug>, String>) {
    st.scanning = false;
    if st.doc.transforms != st.scan_transforms {
        show_toast(st, "The image changed while it was being read. Run Suggest redactions again.");
        return;
    }
    match result {
        Ok(list) => {
            let (w, h) = (st.doc.width as f32, st.doc.height as f32);
            let covered = |b: &Bx| {
                st.doc.items.iter().any(|it| matches!(&it.shape, Shape::Redact { rect, .. } if rect.contains(pt(b.x0, b.y0), 0.5) && rect.contains(pt(b.x1, b.y1), 0.5)))
            };
            let list: Vec<Sug> = list
                .into_iter()
                .map(|s| {
                    let r = s.rect.grow(2.0);
                    Sug { kind: s.kind, rect: Bx { x0: r.x0.max(0.0), y0: r.y0.max(0.0), x1: r.x1.min(w), y1: r.y1.min(h) } }
                })
                .filter(|s| s.rect.w() >= 1.0 && s.rect.h() >= 1.0 && !covered(&s.rect))
                .collect();
            if list.is_empty() {
                show_toast(st, "No private details were found. Check the image yourself before sharing.");
            }
            st.suggestions = list;
        }
        Err(e) => show_toast(st, e),
    }
}

/// What to do after a click is handled and the state is released.
enum After {
    Nothing,
    Destroy,
}

fn activate(hwnd: HWND, h: H) {
    let after = with(hwnd, |st| {
        match h {
            H::Tool(t) => set_tool(st, t),
            H::Color(_) | H::Stroke(_) | H::Size(_) | H::Marker(_) | H::RedactColor(_) => apply_style(st, h),
            H::Undo => {
                if st.drag == Drag::None {
                    commit_edit(st);
                    if st.hist.undo() {
                        st.refresh();
                    }
                }
            }
            H::Redo => {
                if st.drag == Drag::None {
                    commit_edit(st);
                    if st.hist.redo() {
                        st.refresh();
                    }
                }
            }
            H::Suggest => start_scan(st),
            H::Copy => match copy(st) {
                Ok(()) => show_toast(st, "Copied the annotated image."),
                Err(e) => show_toast(st, e),
            },
            H::Save => match save(st) {
                Ok(m) => show_toast(st, m),
                Err(e) => show_toast(st, e),
            },
            H::ApplyCrop => {
                if let Some(c) = st.crop.take() {
                    if eo::crop_pixels(&c, st.doc.width, st.doc.height).is_some() {
                        st.push(vec![Op::Crop { rect: c }]);
                        st.zoom = None;
                        set_tool(st, Tool::Select);
                    }
                }
            }
            H::RotateLeft | H::RotateRight => {
                st.push(vec![Op::Rotate { clockwise: h == H::RotateRight }]);
                st.zoom = None;
            }
            H::Scale(p) => {
                let w = ((st.doc.width as u64 * p as u64) / 100).max(1) as u32;
                let hh = ((st.doc.height as u64 * p as u64) / 100).max(1) as u32;
                st.push(vec![Op::Resize { width: w, height: hh }]);
                st.zoom = None;
            }
            H::RedactAll => {
                let sugs = std::mem::take(&mut st.suggestions);
                let first = st.hist.next_id();
                let ops = (first..).zip(sugs).map(|(id, s)| Op::Add { id, shape: redact_shape(st, s.rect) }).collect();
                st.push(ops);
            }
            H::IgnoreAll => st.suggestions.clear(),
            H::SugRedact(i) => {
                if i < st.suggestions.len() {
                    let s = st.suggestions.remove(i);
                    let id = st.hist.next_id();
                    let shape = redact_shape(st, s.rect);
                    st.push(vec![Op::Add { id, shape }]);
                }
            }
            H::SugIgnore(i) => {
                if i < st.suggestions.len() {
                    st.suggestions.remove(i);
                }
            }
            H::PromptSave => match save(st) {
                Ok(_) => return After::Destroy,
                Err(e) => {
                    st.prompt = false;
                    show_toast(st, e);
                }
            },
            H::PromptDiscard => return After::Destroy,
            H::PromptCancel => st.prompt = false,
            H::Canvas | H::Modal => {}
        }
        st.view_dirty = true;
        After::Nothing
    });
    if let Some(After::Destroy) = after {
        with(hwnd, |st| st.prompt = false);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    redraw(hwnd);
}

fn handle_at(st: &State, v: &View, handles: &[Pt], p: POINT) -> Option<usize> {
    let reach = st.px(7);
    handles.iter().position(|h| {
        let s = v.scr(*h);
        (s.x - p.x).abs() <= reach && (s.y - p.y).abs() <= reach
    })
}

fn edit_box(e: &TextEdit) -> Bx {
    let (tw, th) = eo::text_extent(&e.text, e.size);
    Bx { x0: e.at.x, y0: e.at.y, x1: e.at.x + tw.max(e.size * 0.6), y1: e.at.y + th }
}

/// A press on the canvas: start the drag the tool and the pointer position call for.
fn canvas_down(st: &mut State, p: POINT, middle: bool) {
    if st.orig.is_none() {
        return;
    }
    let v = st.view();
    if middle || st.space {
        if st.zoom.is_none() {
            st.zoom = Some(v.s);
            st.pan = (0.0, 0.0);
        }
        st.drag = Drag::Pan { from: p, pan0: st.pan };
        return;
    }
    let ip = v.img(p);
    let tol = (st.px(6) as f64 / v.s) as f32;
    if let Some(e) = &st.edit {
        let b = edit_box(e);
        if b.contains(ip, tol) {
            let caret = eo::caret_at(&e.text, e.size, ip.x - e.at.x, ip.y - e.at.y);
            if let Some(e) = st.edit.as_mut() {
                e.caret = caret;
            }
            st.caret_on = true;
            st.view_dirty = true;
        } else {
            commit_edit(st);
        }
        return;
    }
    if st.tool == Tool::Crop {
        let (w, h) = (st.doc.width as f32, st.doc.height as f32);
        let ip = pt(ip.x.clamp(0.0, w), ip.y.clamp(0.0, h));
        if let Some(c) = st.crop {
            if let Some(idx) = handle_at(st, &v, &eo::box_handles(&c), p) {
                st.drag = Drag::CropHandle { idx, orig: c };
                return;
            }
            if c.contains(ip, 0.0) {
                st.drag = Drag::CropMove { start: ip, orig: c };
                return;
            }
        }
        st.crop = Some(Bx::new(ip, ip));
        st.drag = Drag::CropNew { start: ip };
        return;
    }
    if let Some(id) = st.selected {
        if let Some(shape) = st.doc.get(id) {
            if let Some(idx) = handle_at(st, &v, &shape.handles(), p) {
                st.drag = Drag::Handle { id, idx, now: ip };
                st.view_dirty = true;
                return;
            }
            if st.tool != Tool::Text && shape.hit(ip, tol) {
                st.drag = Drag::Move { id, start: ip, now: ip };
                st.view_dirty = true;
                return;
            }
        }
    }
    match st.tool {
        Tool::Select => {
            st.selected = st.doc.pick(ip, tol);
            if let Some(id) = st.selected {
                st.drag = Drag::Move { id, start: ip, now: ip };
            }
            st.view_dirty = true;
        }
        Tool::Text => {
            let picked = st.doc.pick(ip, tol).and_then(|id| match st.doc.get(id) {
                Some(Shape::Text { at, text, color, size }) => Some((id, *at, text.clone(), *color, *size)),
                _ => None,
            });
            match picked {
                Some((id, at, text, color, size)) => {
                    begin_edit(st, Some(id), at, text, color, size);
                    if let Some(e) = st.edit.as_mut() {
                        e.caret = eo::caret_at(&e.text, e.size, ip.x - at.x, ip.y - at.y);
                    }
                }
                None => {
                    let size = SIZES[st.size];
                    let (_, _, lh) = eo::caret_pos("", size, 0);
                    let color = st.style_color();
                    begin_edit(st, None, pt(ip.x, ip.y - lh / 2.0), String::new(), color, size);
                }
            }
        }
        Tool::Step => {
            let id = st.hist.next_id();
            let shape = Shape::Step { at: ip, color: Rgb::from_colorref(gdi::ACCENT), size: SIZES[st.size] * STEP_SCALE };
            st.push(vec![Op::Add { id, shape }]);
            st.selected = Some(id);
        }
        Tool::Highlight => {
            st.selected = None;
            st.drag = Drag::Stroke { points: vec![ip] };
            st.view_dirty = true;
        }
        _ => {
            st.selected = None;
            st.drag = Drag::Create { start: ip, now: ip };
            st.view_dirty = true;
        }
    }
}

fn canvas_move(st: &mut State, p: POINT) -> bool {
    let v = st.view();
    let ip = v.img(p);
    let (w, h) = (st.doc.width as f32, st.doc.height as f32);
    let clamp = |q: Pt| pt(q.x.clamp(0.0, w), q.y.clamp(0.0, h));
    let shift = st.shift;
    match &mut st.drag {
        Drag::None => return false,
        Drag::Pan { from, pan0 } => st.pan = (pan0.0 + (p.x - from.x) as f64, pan0.1 + (p.y - from.y) as f64),
        Drag::Create { now, .. } | Drag::Move { now, .. } | Drag::Handle { now, .. } => *now = ip,
        Drag::Stroke { points } => {
            let min = (1.5 / v.s).max(1.0) as f32;
            if points.last().map(|l| l.dist(ip) >= min).unwrap_or(true) {
                points.push(ip);
            }
        }
        Drag::CropNew { start } => {
            let s = *start;
            let end = clamp(if shift { eo::square(s, ip) } else { ip });
            st.crop = Some(Bx::new(s, end));
        }
        Drag::CropHandle { idx, orig } => {
            let b = eo::resize_box(orig, *idx, clamp(ip), shift);
            st.crop = Some(b);
        }
        Drag::CropMove { start, orig } => {
            let dx = (ip.x - start.x).clamp(-orig.x0, w - orig.x1);
            let dy = (ip.y - start.y).clamp(-orig.y0, h - orig.y1);
            st.crop = Some(orig.offset(dx, dy));
        }
    }
    st.view_dirty = true;
    true
}

/// Whether a finished shape is big enough to keep (a click without a drag draws nothing).
fn meaningful(shape: &Shape, min: f32) -> bool {
    match shape {
        Shape::Arrow { from, to, .. } | Shape::Line { from, to, .. } => from.dist(*to) >= min,
        Shape::Highlight { points, .. } => points.len() >= 2,
        _ => shape.box_of().map(|b| b.w() >= min && b.h() >= min).unwrap_or(true),
    }
}

fn canvas_up(st: &mut State) {
    let drag = std::mem::replace(&mut st.drag, Drag::None);
    let min = (st.px(4) as f64 / st.view().s) as f32;
    match drag {
        Drag::Create { start, now } => {
            let shape = st.new_shape(start, now);
            if meaningful(&shape, min.max(1.0)) {
                let id = st.hist.next_id();
                st.push(vec![Op::Add { id, shape }]);
                st.selected = Some(id);
            }
        }
        Drag::Stroke { points } => {
            let shape = Shape::Highlight { points, color: Rgb::from_colorref(gdi::STATUS_BLOCKED), width: MARKERS[st.marker] };
            if meaningful(&shape, min) {
                let id = st.hist.next_id();
                st.push(vec![Op::Add { id, shape }]);
            }
        }
        Drag::Move { id, start, now } => {
            if start != now {
                if let Some(s) = st.doc.get(id) {
                    let shape = s.translate(now.x - start.x, now.y - start.y);
                    st.push(vec![Op::Update { id, shape }]);
                }
            }
        }
        Drag::Handle { id, idx, now } => {
            if let Some(s) = st.doc.get(id) {
                let shape = s.drag_handle(idx, now, st.shift);
                if &shape != s {
                    st.push(vec![Op::Update { id, shape }]);
                }
            }
        }
        Drag::CropNew { .. } if st.crop.map(|c| c.w() < 2.0 || c.h() < 2.0).unwrap_or(true) => st.crop = None,
        _ => {}
    }
    st.view_dirty = true;
}

/// Esc: back out one level.
fn escape(st: &mut State) {
    if st.prompt {
        st.prompt = false;
    } else if st.edit.is_some() {
        commit_edit(st);
    } else if st.drag != Drag::None {
        match std::mem::replace(&mut st.drag, Drag::None) {
            Drag::CropNew { .. } => st.crop = None,
            Drag::CropHandle { orig, .. } | Drag::CropMove { orig, .. } => st.crop = Some(orig),
            _ => {}
        }
    } else if st.tool == Tool::Crop && st.crop.is_some() {
        st.crop = None;
    } else if st.selected.is_some() {
        st.selected = None;
    } else if st.tool != Tool::Select {
        st.tool = Tool::Select;
    }
    st.view_dirty = true;
}

fn zoom_at(st: &mut State, p: POINT, factor: f64) {
    let v = st.view();
    let q = ((p.x as f64 - v.ox) / v.s, (p.y as f64 - v.oy) / v.s);
    let s = (v.s * factor).clamp(0.02, 16.0);
    set_zoom_keeping(st, s, p, q);
}

/// Sets zoom `s` so image point `q` stays under screen point `p`.
fn set_zoom_keeping(st: &mut State, s: f64, p: POINT, q: (f64, f64)) {
    let c = st.canvas();
    let (iw, ih) = (st.doc.width as f64, st.doc.height as f64);
    let base_x = c.left as f64 + ((c.right - c.left) as f64 - iw * s) / 2.0;
    let base_y = c.top as f64 + ((c.bottom - c.top) as f64 - ih * s) / 2.0;
    st.zoom = Some(s);
    st.pan = (p.x as f64 - q.0 * s - base_x, p.y as f64 - q.1 * s - base_y);
}

fn canvas_center(st: &State) -> POINT {
    let c = st.canvas();
    POINT { x: (c.left + c.right) / 2, y: (c.top + c.bottom) / 2 }
}

/// Keyboard handling. Returns a hit to activate after the state is released.
fn key(st: &mut State, vk: VIRTUAL_KEY) -> Option<H> {
    let ctrl = key_down(VK_CONTROL);
    let shift = key_down(VK_SHIFT);
    if st.prompt {
        match vk {
            VK_ESCAPE => st.prompt = false,
            VK_TAB => st.hits.cycle(shift, |h| h.in_prompt()),
            VK_RETURN => return Some(st.hits.focus.filter(|h| h.in_prompt()).unwrap_or(H::PromptSave)),
            _ => {}
        }
        return None;
    }
    if st.edit.is_some() {
        if ctrl && vk.0 == b'S' as u16 {
            return Some(H::Save);
        }
        edit_key(st, vk, shift);
        return None;
    }
    if ctrl {
        match vk.0 {
            k if k == b'Z' as u16 && shift => return Some(H::Redo),
            k if k == b'Z' as u16 => return Some(H::Undo),
            k if k == b'Y' as u16 => return Some(H::Redo),
            k if k == b'S' as u16 => return Some(H::Save),
            k if k == b'C' as u16 => return Some(H::Copy),
            k if k == b'0' as u16 || k == VK_NUMPAD0.0 => {
                st.zoom = None;
                st.pan = (0.0, 0.0);
            }
            k if k == b'1' as u16 || k == VK_NUMPAD1.0 => {
                let p = canvas_center(st);
                zoom_at(st, p, 1.0 / st.view().s);
            }
            k if k == VK_OEM_PLUS.0 || k == VK_ADD.0 => {
                let p = canvas_center(st);
                zoom_at(st, p, 1.25);
            }
            k if k == VK_OEM_MINUS.0 || k == VK_SUBTRACT.0 => {
                let p = canvas_center(st);
                zoom_at(st, p, 0.8);
            }
            _ => {}
        }
        return None;
    }
    match vk {
        VK_ESCAPE => escape(st),
        VK_DELETE | VK_BACK => {
            if let (Some(id), Drag::None) = (st.selected, &st.drag) {
                st.push(vec![Op::Remove { id }]);
                st.selected = None;
            }
        }
        VK_RETURN => {
            if let Some(f) = st.hits.focus {
                return Some(f);
            }
            if st.tool == Tool::Crop && st.crop.is_some() {
                return Some(H::ApplyCrop);
            }
        }
        VK_TAB => st.hits.cycle(shift, |h| h.focusable() && !h.in_prompt()),
        VK_SPACE => st.space = true,
        _ => {
            if let Some(t) = GROUPS.iter().flat_map(|g| g.iter()).find(|t| t.key() as u16 == vk.0) {
                set_tool(st, *t);
            }
        }
    }
    st.view_dirty = true;
    None
}

fn cursor_for(st: &State) -> PCWSTR {
    let p = st.mouse;
    if st.prompt {
        return if st.hits.at(p).map(|h| h.in_prompt()).unwrap_or(false) { IDC_HAND } else { IDC_ARROW };
    }
    match st.hits.at(p) {
        Some(H::Canvas) => {}
        Some(_) => return IDC_HAND,
        None => return IDC_ARROW,
    }
    if st.orig.is_none() {
        return IDC_ARROW;
    }
    if st.space || matches!(st.drag, Drag::Pan { .. }) {
        return IDC_SIZEALL;
    }
    let v = st.view();
    let ip = v.img(p);
    let tol = (st.px(6) as f64 / v.s) as f32;
    let sizing = |idx: usize, ends: bool| {
        if ends {
            return IDC_CROSS;
        }
        match idx {
            0 | 2 => IDC_SIZENWSE,
            1 | 3 => IDC_SIZENESW,
            4 | 6 => IDC_SIZENS,
            _ => IDC_SIZEWE,
        }
    };
    if let Some(e) = &st.edit {
        return if edit_box(e).contains(ip, tol) { IDC_IBEAM } else { IDC_ARROW };
    }
    if st.tool == Tool::Crop {
        if let Some(c) = st.crop {
            if let Some(i) = handle_at(st, &v, &eo::box_handles(&c), p) {
                return sizing(i, false);
            }
            if c.contains(ip, 0.0) {
                return IDC_SIZEALL;
            }
        }
        return IDC_CROSS;
    }
    if let Some(s) = st.selected.and_then(|id| st.doc.get(id)) {
        if let Some(i) = handle_at(st, &v, &s.handles(), p) {
            return sizing(i, s.box_of().is_none());
        }
        if st.tool != Tool::Text && s.hit(ip, tol) {
            return IDC_SIZEALL;
        }
    }
    match st.tool {
        Tool::Select => {
            if st.doc.pick(ip, tol).is_some() {
                IDC_SIZEALL
            } else {
                IDC_ARROW
            }
        }
        Tool::Text => IDC_IBEAM,
        t if t.draws() => IDC_CROSS,
        _ => IDC_ARROW,
    }
}

// -------------------------------------------------------------------------------------------------------------------
// Window procedure.

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            with(hwnd, |st| paint(st, dc));
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_APP_LOADED => {
            let result = *Box::from_raw(lp.0 as *mut Result<Loaded, String>);
            with(hwnd, |st| loaded(st, result));
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_APP_OCR => {
            let result = *Box::from_raw(lp.0 as *mut Result<Vec<Sug>, String>);
            with(hwnd, |st| scanned(st, result));
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let p = ui::point(lp);
            let changed = with(hwnd, |st| {
                if !st.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    st.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                st.mouse = p;
                st.shift = wp.0 & 0x0004 != 0;
                if canvas_move(st, p) {
                    return true;
                }
                let hover = if st.prompt { st.hits.at(p).filter(|h| h.in_prompt()) } else { st.hits.at(p).filter(|h| *h != H::Canvas) };
                if hover != st.hits.hover {
                    st.hits.hover = hover;
                    return true;
                }
                false
            })
            .unwrap_or(false);
            if changed {
                redraw(hwnd);
            }
            return LRESULT(0);
        }
        0x02A3 => {
            // WM_MOUSELEAVE
            with(hwnd, |st| {
                st.tracking = false;
                st.hits.hover = None;
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MBUTTONDOWN => {
            let p = ui::point(lp);
            let _ = SetFocus(Some(hwnd));
            let middle = msg == WM_MBUTTONDOWN;
            with(hwnd, |st| {
                st.shift = wp.0 & 0x0004 != 0;
                st.hits.focus = None;
                st.press = None;
                let hit = st.hits.at(p);
                if st.prompt {
                    st.press = hit.filter(|h| h.in_prompt());
                    return;
                }
                match hit {
                    Some(H::Canvas) => {
                        canvas_down(st, p, middle);
                        // Double-click on text with Select edits it.
                        if msg == WM_LBUTTONDBLCLK && st.tool == Tool::Select {
                            if let Drag::Move { id, .. } = st.drag {
                                if let Some(Shape::Text { at, text, color, size }) = st.doc.get(id).cloned() {
                                    st.drag = Drag::None;
                                    begin_edit(st, Some(id), at, text, color, size);
                                }
                            }
                        }
                    }
                    Some(h) if !middle => st.press = Some(h),
                    _ => {}
                }
            });
            let _ = SetCapture(hwnd);
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONUP | WM_MBUTTONUP => {
            let p = ui::point(lp);
            let fire = with(hwnd, |st| {
                st.shift = wp.0 & 0x0004 != 0;
                canvas_up(st);
                let pressed = st.press.take()?;
                (st.hits.at(p) == Some(pressed)).then_some(pressed)
            })
            .flatten();
            let _ = ReleaseCapture();
            if let Some(h) = fire {
                activate(hwnd, h);
            }
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            // Another window took the mouse mid-drag: keep what was drawn so far.
            with(hwnd, |st| {
                if st.drag != Drag::None {
                    canvas_up(st);
                }
            });
            redraw(hwnd);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            let keys = wp.0 & 0xFFFF;
            let mut p = ui::point(lp);
            let _ = ScreenToClient(hwnd, &mut p);
            with(hwnd, |st| {
                if st.orig.is_none() || st.prompt {
                    return;
                }
                if keys & 0x0008 != 0 && msg == WM_MOUSEWHEEL {
                    zoom_at(st, p, if delta > 0 { 1.25 } else { 0.8 });
                } else if st.zoom.is_some() {
                    let step = delta as f64 * st.px(120) as f64 / 120.0;
                    if msg == WM_MOUSEHWHEEL || keys & 0x0004 != 0 {
                        st.pan.0 += if msg == WM_MOUSEHWHEEL { -step } else { step };
                    } else {
                        st.pan.1 += step;
                    }
                }
            });
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                let c = with(hwnd, |st| cursor_for(st)).unwrap_or(IDC_ARROW);
                SetCursor(Some(LoadCursorW(None, c).unwrap_or_default()));
                return LRESULT(1);
            }
        }
        WM_KEYDOWN => {
            let fire = with(hwnd, |st| key(st, VIRTUAL_KEY(wp.0 as u16))).flatten();
            let release = with(hwnd, |st| st.drag == Drag::None).unwrap_or(true);
            if release && GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            if let Some(h) = fire {
                activate(hwnd, h);
            }
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_KEYUP => {
            if wp.0 as u16 == VK_SPACE.0 {
                with(hwnd, |st| st.space = false);
            }
            return LRESULT(0);
        }
        WM_CHAR => {
            with(hwnd, |st| edit_char(st, wp.0 as u16));
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_TOAST => {
                    let _ = KillTimer(Some(hwnd), TIMER_TOAST);
                    with(hwnd, |st| st.toast = None);
                }
                TIMER_CARET => {
                    with(hwnd, |st| st.caret_on = !st.caret_on);
                }
                _ => {}
            }
            redraw(hwnd);
            return LRESULT(0);
        }
        WM_SIZE => redraw(hwnd),
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            let scale = with(hwnd, |st| st.fonts.scale).unwrap_or(1.0);
            info.ptMinTrackSize = POINT { x: (760.0 * scale) as i32, y: (520.0 * scale) as i32 };
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let dpi = (wp.0 & 0xFFFF) as f64;
            let r = *(lp.0 as *const RECT);
            with(hwnd, |st| st.fonts = Fonts::new(dpi / 96.0));
            let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            return LRESULT(0);
        }
        WM_CLOSE => {
            let ask = with(hwnd, |st| {
                commit_edit(st);
                if st.hist.dirty() && st.orig.is_some() {
                    st.prompt = true;
                    st.hits.focus = None;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if ask {
                redraw(hwnd);
            } else {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_TOAST);
            let _ = KillTimer(Some(hwnd), TIMER_CARET);
            EDITORS.with(|m| {
                if let Ok(mut m) = m.try_borrow_mut() {
                    m.remove(&key_of(hwnd));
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

    fn test_dir(name: &str) -> PathBuf {
        let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("editor-test").join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A light app-like screenshot with a few lines of dark text.
    fn sample(w: u32, h: u32) -> Image {
        let mut img = Image::filled(w, h, Rgb(0xF4, 0xF4, 0xF2));
        eo::draw_shape(&mut img, &Shape::Redact { rect: Bx::new(pt(0.0, 0.0), pt(w as f32, 56.0)), color: Rgb(0x22, 0x26, 0x30) }, 0);
        let line = |img: &mut Image, y: f32, t: &str, size: f32| eo::draw_shape(img, &Shape::Text { at: pt(40.0, y), text: t.into(), color: Rgb(0x20, 0x20, 0x20), size }, 0);
        line(&mut img, 90.0, "Invoice 2041 for Northwind Traders", 28.0);
        line(&mut img, 150.0, "Contact: jane.doe@example.com", 20.0);
        line(&mut img, 190.0, "Card 4242 4242 4242 4242, expires 09/29", 20.0);
        line(&mut img, 230.0, "Total due: 1,280.00", 20.0);
        img
    }

    fn write_png(dir: &Path, name: &str, img: &Image) -> PathBuf {
        let png = crate::save::encode_png(&img.px, img.w, img.h).unwrap();
        crate::save::write_atomic(dir, name, &png).unwrap()
    }

    #[test]
    fn file_names_sit_next_to_the_original() {
        let p = Path::new(r"C:\Shots\KELVRA Capture 2026-01-02 101010.png");
        assert_eq!(annotated_path(p), Path::new(r"C:\Shots\KELVRA Capture 2026-01-02 101010 (annotated).png"));
        assert_eq!(project_path(p), Path::new(r"C:\Shots\KELVRA Capture 2026-01-02 101010.kcapture.json"));
        assert!(is_derived(&annotated_path(p)));
        assert!(is_derived(Path::new("x (Annotated).PNG")));
        assert!(!is_derived(p));
        assert!(!is_derived(Path::new("annotated.png")));
        assert_eq!(export_for(p), p);
    }

    #[test]
    fn saving_writes_an_exact_redaction_and_leaves_the_original_alone() {
        gdi::load_fonts();
        let dir = test_dir("redact");
        let path = write_png(&dir, "shot.png", &sample(640, 280));
        let before = std::fs::read(&path).unwrap();
        let (px, w, h, _) = crate::share::read_bgra(&path).unwrap();
        let orig = Image { px, w, h };
        let rect = Bx::new(pt(36.4, 146.6), pt(420.2, 178.1));
        let fill = Rgb(0, 0, 0);
        let ops = vec![
            Op::Add { id: 1, shape: Shape::Highlight { points: vec![pt(30.0, 160.0), pt(500.0, 165.0)], color: Rgb(0xF5, 0x9E, 0x0B), width: 20.0 } },
            Op::Add { id: 2, shape: Shape::Redact { rect, color: fill } },
            Op::Add { id: 3, shape: Shape::Arrow { from: pt(600.0, 260.0), to: pt(450.0, 200.0), color: Rgb(0xD9, 0x77, 0x57), width: 4.0 } },
        ];
        let out = write_files(&path, &orig, &ops, false).unwrap().unwrap();
        assert_eq!(out, annotated_path(&path));
        assert_eq!(export_for(&path), out);

        let img = image::open(&out).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (640, 280));
        let (x0, y0, x1, y1) = rect.pixels(640, 280).unwrap();
        assert_eq!((x0, y0, x1, y1), (36, 146, 421, 179));
        for y in y0..y1 {
            for x in x0..x1 {
                assert_eq!(img.get_pixel(x, y).0, [0, 0, 0, 255], "pixel {x},{y}");
            }
        }
        // The text under the redaction is gone, and the original file is byte for byte the same.
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let saved = Project::from_json(&std::fs::read_to_string(project_path(&path)).unwrap()).unwrap();
        assert_eq!(saved.ops, ops);
        assert_eq!((saved.width, saved.height), (640, 280));

        // Reopening restores the edits.
        let l = load(&path).unwrap();
        assert_eq!(l.ops, ops);
        assert!(l.note.is_none());

        // Saving with no edits removes the derived files.
        assert_eq!(write_files(&path, &orig, &[], false).unwrap(), None);
        assert!(!annotated_path(&path).exists() && !project_path(&path).exists());
        assert_eq!(export_for(&path), path);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pump(until: &dyn Fn() -> bool) {
        let start = std::time::Instant::now();
        while start.elapsed().as_secs() < 20 && !until() {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn shot(hwnd: HWND, out: &Path) {
        with(hwnd, |st| {
            let c = st.client();
            let dib = Dib::new(c.right, c.bottom).unwrap();
            paint(st, dib.dc);
            let len = (c.right * c.bottom * 4) as usize;
            let px = unsafe { std::slice::from_raw_parts(dib.bits, len) }.to_vec();
            let png = crate::save::encode_png(&px, c.right as u32, c.bottom as u32).unwrap();
            std::fs::write(out, png).unwrap();
        })
        .unwrap();
    }

    #[test]
    fn the_editor_renders_off_screen() {
        gdi::load_fonts();
        let dir = test_dir("render");
        let shots = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("editor-shots");
        std::fs::create_dir_all(&shots).unwrap();
        let path = write_png(&dir, "shot.png", &sample(900, 520));
        let hwnd = create_window(&path, false).unwrap();
        unsafe {
            let mut wr = RECT { left: 0, top: 0, right: 1280, bottom: 820 };
            let _ = AdjustWindowRectEx(&mut wr, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE::default());
            let _ = SetWindowPos(hwnd, None, -32000, -32000, wr.right - wr.left, wr.bottom - wr.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        pump(&|| with(hwnd, |st| st.orig.is_some() || st.load_error.is_some()).unwrap_or(true));
        with(hwnd, |st| {
            assert!(st.load_error.is_none());
            let c = Rgb::from_colorref(gdi::ACCENT);
            st.push(vec![Op::Add { id: 1, shape: Shape::Arrow { from: pt(760.0, 420.0), to: pt(560.0, 300.0), color: c, width: 4.0 } }]);
            st.push(vec![Op::Add { id: 2, shape: Shape::Rectangle { rect: Bx::new(pt(30.0, 80.0), pt(520.0, 128.0)), color: Rgb::from_colorref(gdi::STATUS_ERROR), width: 4.0 } }]);
            st.push(vec![Op::Add { id: 3, shape: Shape::Ellipse { rect: Bx::new(pt(560.0, 380.0), pt(860.0, 480.0)), color: Rgb::from_colorref(BLUE), width: 2.0 } }]);
            st.push(vec![Op::Add { id: 4, shape: Shape::Step { at: pt(560.0, 104.0), color: c, size: 36.0 } }]);
            st.push(vec![Op::Add { id: 5, shape: Shape::Step { at: pt(20.0, 240.0), color: c, size: 36.0 } }]);
            st.push(vec![Op::Add { id: 6, shape: Shape::Highlight { points: vec![pt(36.0, 245.0), pt(260.0, 246.0)], color: Rgb::from_colorref(gdi::STATUS_BLOCKED), width: 20.0 } }]);
            st.push(vec![Op::Add { id: 7, shape: Shape::Redact { rect: Bx::new(pt(36.0, 186.0), pt(360.0, 216.0)), color: Rgb(0, 0, 0) } }]);
            st.push(vec![Op::Add { id: 8, shape: Shape::Text { at: pt(600.0, 250.0), text: "Check the total".into(), color: c, size: 24.0 } }]);
            st.push(vec![Op::Add { id: 9, shape: Shape::Blur { rect: Bx::new(pt(560.0, 140.0), pt(860.0, 200.0)) } }]);
            st.selected = Some(2);
            st.tool = Tool::Rectangle;
            st.suggestions = vec![Sug { kind: "Email".into(), rect: Bx::new(pt(120.0, 148.0), pt(330.0, 176.0)) }];
            assert_eq!(st.doc.step_number(5), Some(2));
        });
        shot(hwnd, &shots.join("editor-annotations.png"));

        with(hwnd, |st| {
            st.selected = None;
            st.suggestions.clear();
            set_tool(st, Tool::Text);
            begin_edit(st, None, pt(600.0, 300.0), "Ask finance\nbefore paying".into(), Rgb::from_colorref(gdi::TEXT), 24.0);
            if let Some(e) = st.edit.as_mut() {
                e.caret = 11;
            }
        });
        shot(hwnd, &shots.join("editor-text.png"));

        with(hwnd, |st| {
            commit_edit(st);
            set_tool(st, Tool::Crop);
            st.crop = Some(Bx::new(pt(20.0, 70.0), pt(700.0, 300.0)));
        });
        shot(hwnd, &shots.join("editor-crop.png"));

        with(hwnd, |st| {
            activate_inline(st, H::ApplyCrop);
            st.push(vec![Op::Rotate { clockwise: true }]);
            assert_eq!((st.doc.width, st.doc.height), (230, 680));
            st.prompt = true;
        });
        shot(hwnd, &shots.join("editor-prompt.png"));

        with(hwnd, |st| {
            st.prompt = false;
            assert!(st.hist.undo() && st.hist.undo());
            st.refresh();
            assert_eq!((st.doc.width, st.doc.height), (900, 520));
            st.tool = Tool::Select;
            let c = st.canvas();
            set_zoom_keeping(st, 2.0, POINT { x: (c.left + c.right) / 2, y: (c.top + c.bottom) / 2 }, (600.0, 120.0));
        });
        shot(hwnd, &shots.join("editor-zoom.png"));

        // The view the window shows equals what Save writes.
        with(hwnd, |st| {
            st.zoom = None;
            st.view_dirty = true;
            ensure_view(st);
            let flat = eo::render(st.orig.as_ref().unwrap(), &st.doc);
            let view = st.view.as_ref().unwrap();
            let shown = unsafe { std::slice::from_raw_parts(view.bits, flat.px.len()) };
            assert!(shown == &flat.px[..]);
            st.hist.mark_saved();
        });
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        assert!(with(hwnd, |_| ()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs the state part of a click without a window round trip.
    fn activate_inline(st: &mut State, h: H) {
        if h == H::ApplyCrop {
            if let Some(c) = st.crop.take() {
                st.push(vec![Op::Crop { rect: c }]);
                set_tool(st, Tool::Select);
            }
        }
    }
}
