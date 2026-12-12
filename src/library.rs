//! The main window: the Library (masonry grid or compact list), the Viewer and Settings. Everything is drawn with
//! GDI in the KELVRA tokens; the only Windows dialog is the folder picker the user asked for.
//!
//! Library: click opens the Viewer; Ctrl+click and Shift+click select; arrow keys move by position; Space selects;
//! Enter opens; Ctrl+A selects all; Ctrl+C copies; Delete asks first; Ctrl+F searches; drag a tile out to drop the
//! file into another app. Viewer: Fit, Fit Width, 100%, zoom (Ctrl+wheel, + and -), pan (drag), a thumbnail rail and
//! a minimap for long captures; Esc goes back with the selection and scroll position kept.
//!
//! Thumbnails and the full view are decoded on worker threads and posted back. Only the capture open in the Viewer
//! is held at full size, and very large ones are decoded within a pixel budget.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::keys::{self, Action, Combo};
use crate::layout::{self, Tile, Zoom};
use crate::{hook, import, media, save, share, startup};

const WM_APP_THUMB: u32 = WM_APP + 30;
const WM_APP_FULL: u32 = WM_APP + 31;
/// Text read from a capture for Copy text. `lparam` is a `Box<Result<String, String>>`.
const WM_APP_TEXT: u32 = WM_APP + 32;
const TIMER_SNIP: usize = 1;
const TIMER_TOAST: usize = 2;

const MAX_ITEMS: usize = 1000;
const SIDEBAR_W: i32 = 232;
const HEADER_H: i32 = 148;
const PAD: i32 = 32;
const GAP: i32 = 16;
const COL_MIN: i32 = 220;
const CAPTION: i32 = 44;
const RAIL_W: i32 = 136;
const TOOLBAR_H: i32 = 56;
/// Pixels decoded at most for the Viewer (about 240 MB of BGRA).
const FULL_BUDGET: u64 = 60_000_000;

static THUMB_GEN: AtomicU64 = AtomicU64::new(0);
static FULL_GEN: AtomicU64 = AtomicU64::new(0);

const HIDE_CHOICES: [(u32, &str); 5] = [(5, "5 s"), (10, "10 s"), (30, "30 s"), (60, "1 min"), (0, "Never")];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    Library,
    Viewer,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Filter {
    All,
    Screenshots,
    Videos,
    Favorites,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Act {
    Open,
    CopyImage,
    CopySmaller,
    CopyFile,
    CopyPath,
    Show,
    Favorite,
    Delete,
    /// Opens the editor (annotate, crop, redact).
    Edit,
    /// Reads the text in the capture and copies it.
    CopyText,
    /// Copies the original when an annotated export exists.
    CopyOriginal,
    Pin,
    /// Two selected captures side by side or with a wipe.
    Compare,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Opt {
    AutoCopy,
    LeftEdge,
    Startup,
    Import,
    RecMic,
    RecSys,
    RecCursor,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Nav(View),
    Capture(Action),
    OpenFolder,
    Refresh,
    Filter(Filter),
    ListMode(bool),
    Search,
    Tile(usize),
    Act(Act),
    ClearSelection,
    Back,
    ZoomTo(Zoom),
    ZoomStep(bool),
    Rail,
    RailItem(usize),
    Minimap,
    Image,
    Toggle(Opt),
    Fps(u32),
    Hide(u32),
    ChooseFolder,
    RestoreFolder,
    RetrySave,
    SaveToDefault,
    ClipboardSettings,
    KeyboardSettings,
    Setup,
    KeyChange(usize),
    KeyTest(usize),
    KeyClear(usize),
    KeyReset(usize),
    ConfirmDelete,
    ConfirmCancel,
    Scroll,
    Modal,
}

impl Hit {
    fn focusable(self) -> bool {
        !matches!(self, Hit::Tile(_) | Hit::Image | Hit::Scroll | Hit::Modal | Hit::Minimap | Hit::RailItem(_))
    }
}

struct Item {
    path: PathBuf,
    name: String,
    modified: SystemTime,
    bytes: u64,
    size: Option<(u32, u32)>,
    thumb: Option<Dib>,
    failed: bool,
    video: bool,
    imported: bool,
    duration: Option<u64>,
}

struct Full {
    path: PathBuf,
    dib: Dib,
    /// Original width / decoded width (1.0 unless the budget scaled it down).
    factor: f64,
    minimap: Option<Dib>,
}

struct Fonts {
    title: HFONT,
    body: HFONT,
    body_b: HFONT,
    small: HFONT,
    small_b: HFONT,
    mono: HFONT,
}

impl Fonts {
    fn new(scale: f64) -> Fonts {
        let p = |v: i32| (v as f64 * scale).round() as i32;
        Fonts {
            title: gdi::font(p(22), 600, false),
            body: gdi::font(p(14), 400, false),
            body_b: gdi::font(p(14), 600, false),
            small: gdi::font(p(12), 400, false),
            small_b: gdi::font(p(12), 600, false),
            mono: gdi::font(p(11), 400, true),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [self.title, self.body, self.body_b, self.small, self.small_b, self.mono] {
            gdi::delete_font(f);
        }
    }
}

struct State {
    hwnd: HWND,
    scale: f64,
    fonts: Fonts,
    icon: HICON,
    view: View,
    save_folder: PathBuf,
    items: Vec<Item>,
    /// Indices into `items` that pass the filter and search, in display order.
    visible: Vec<usize>,
    filter: Filter,
    query: String,
    search_focus: bool,
    list_mode: bool,
    /// The keyboard cursor and the Viewer's capture (an index into `items`).
    current: Option<usize>,
    selected: HashSet<PathBuf>,
    anchor: Option<usize>,
    hover: Option<Hit>,
    focus: Option<Hit>,
    press: Option<(Hit, POINT)>,
    hits: Vec<(RECT, Hit)>,
    /// Scroll offset and content height for the Library and Settings.
    scroll: [i32; 2],
    content_h: [i32; 2],
    viewport: RECT,
    track: RECT,
    thumb_rect: RECT,
    scroll_drag: Option<(i32, i32)>,
    /// Tile rectangles in content coordinates, parallel to `visible`.
    tiles: Vec<RECT>,
    // Viewer
    full: Option<Full>,
    full_req: Option<PathBuf>,
    zoom: Zoom,
    pan: (f64, f64),
    pan_drag: Option<(POINT, (f64, f64))>,
    rail: bool,
    image_area: RECT,
    shown: (f64, f64),
    minimap_rect: RECT,
    // Dialogs and notices
    confirm: Option<Vec<PathBuf>>,
    toast: Option<(String, Instant)>,
    hidden_for_capture: bool,
    sizing: bool,
    tracking: bool,
    // Settings
    recording: Option<Action>,
    testing: Option<Action>,
    tested: HashSet<Action>,
    setup_ran: bool,
    /// The capture to start once the window has stepped aside.
    pending_action: Option<Action>,
}

impl State {
    fn px(&self, v: i32) -> i32 {
        (v as f64 * self.scale).round() as i32
    }

    fn scroll_index(&self) -> usize {
        if self.view == View::Settings {
            1
        } else {
            0
        }
    }

    fn current_item(&self) -> Option<&Item> {
        self.current.and_then(|i| self.items.get(i))
    }

    /// What an action applies to: the selection, or else the current capture.
    fn targets(&self) -> Vec<PathBuf> {
        if self.view != View::Viewer && !self.selected.is_empty() {
            return self.visible.iter().filter_map(|&i| self.items.get(i)).filter(|it| self.selected.contains(&it.path)).map(|it| it.path.clone()).collect();
        }
        self.current_item().map(|it| vec![it.path.clone()]).unwrap_or_default()
    }
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

// ---------------------------------------------------------------------------------------------------------------
// Listing.

/// Captures in `folders`, newest first. KELVRA's own files everywhere, plus every picture in the Windows Screenshots
/// folder when importing is on. Each file is listed once.
fn scan(folders: &[PathBuf], screenshots: Option<&Path>, import_on: bool, limit: usize) -> (Vec<(PathBuf, SystemTime, u64, bool)>, usize) {
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for dir in folders {
        let is_shots = screenshots.map(|s| s == dir.as_path()).unwrap_or(false);
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".part") || !(media::is_picture(&path) || media::is_video(&path)) {
                continue;
            }
            // Annotated exports belong to their original; they are reached through it, not listed twice.
            if crate::editor::is_derived(&path) {
                continue;
            }
            let ours = import::is_kelvra_name(&name);
            let imported = !ours && is_shots && import_on && media::is_picture(&path);
            if !ours && !imported {
                continue;
            }
            if !seen.insert(path.display().to_string().to_lowercase()) {
                continue;
            }
            let Ok(m) = e.metadata() else { continue };
            if !m.is_file() {
                continue;
            }
            files.push((path, m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len(), imported));
        }
    }
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let total = files.len();
    files.truncate(limit);
    (files, total)
}

fn format_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{} KB", (n + 512) / 1024)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

fn when(t: SystemTime) -> String {
    let d: chrono::DateTime<chrono::Local> = t.into();
    let today = chrono::Local::now().date_naive();
    let day = d.date_naive();
    if day == today {
        format!("Today, {}", d.format("%H:%M"))
    } else if today.pred_opt() == Some(day) {
        format!("Yesterday, {}", d.format("%H:%M"))
    } else {
        d.format("%-d %b %Y, %H:%M").to_string()
    }
}

fn fit(area: RECT, w: i32, h: i32) -> RECT {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    if w <= 0 || h <= 0 || aw <= 0 || ah <= 0 {
        return RECT { left: area.left, top: area.top, right: area.left, bottom: area.top };
    }
    let s = (aw as f64 / w as f64).min(ah as f64 / h as f64);
    let (tw, th) = ((w as f64 * s).round() as i32, (h as f64 * s).round() as i32);
    let left = area.left + (aw - tw) / 2;
    let top = area.top + (ah - th) / 2;
    RECT { left, top, right: left + tw, bottom: top + th }
}

fn matches_query(name: &str, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    q.is_empty() || name.to_lowercase().contains(&q)
}

fn rebuild_visible(st: &mut State) {
    let favorites: HashSet<String> = crate::settings().favorites.into_iter().collect();
    // Text found in the captures counts as a match too.
    let by_text: HashSet<PathBuf> = if st.query.trim().is_empty() { HashSet::new() } else { crate::ocr::search(st.query.trim()) };
    st.visible = st
        .items
        .iter()
        .enumerate()
        .filter(|(_, it)| match st.filter {
            Filter::All => true,
            Filter::Screenshots => !it.video,
            Filter::Videos => it.video,
            Filter::Favorites => favorites.contains(&it.path.display().to_string()),
        })
        .filter(|(_, it)| matches_query(&it.name, &st.query) || by_text.contains(&it.path))
        .map(|(i, _)| i)
        .collect();
    if let Some(c) = st.current {
        if !st.visible.contains(&c) && st.view != View::Viewer {
            st.current = None;
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Workers.

struct Decoded {
    gen: u64,
    path: PathBuf,
    bgra: Vec<u8>,
    width: u32,
    height: u32,
    full: (u32, u32),
    duration: Option<u64>,
}

fn post(hwnd: isize, msg: u32, d: Decoded) {
    let boxed = Box::into_raw(Box::new(d));
    unsafe {
        if PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

fn load_thumbs(hwnd: HWND, paths: Vec<PathBuf>, max: u32) {
    let gen = THUMB_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    if paths.is_empty() {
        return;
    }
    let hwnd = hwnd.0 as isize;
    let _ = std::thread::Builder::new().name("kelvra-capture-thumbs".into()).spawn(move || {
        media::init_worker();
        for path in paths {
            if THUMB_GEN.load(Ordering::SeqCst) != gen {
                return;
            }
            let d = if media::is_video(&path) {
                let duration = media::duration_seconds(&path);
                match media::shell_thumbnail(&path, max as i32) {
                    // The poster's size is not the video's, so the size stays unknown.
                    Some((bgra, width, height)) => Decoded { gen, path, bgra, width, height, full: (0, 0), duration },
                    None => Decoded { gen, path, bgra: Vec::new(), width: 0, height: 0, full: (0, 0), duration },
                }
            } else {
                // An edited capture shows its annotated export.
                match media::decode(&crate::editor::export_for(&path), media::Target::Fit(max, max * 4)) {
                    Some((bgra, width, height, full)) => Decoded { gen, path, bgra, width, height, full, duration: None },
                    None => Decoded { gen, path, bgra: Vec::new(), width: 0, height: 0, full: (0, 0), duration: None },
                }
            };
            post(hwnd, WM_APP_THUMB, d);
        }
    });
}

fn load_full(hwnd: HWND, path: PathBuf) {
    let gen = FULL_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let hwnd = hwnd.0 as isize;
    let _ = std::thread::Builder::new().name("kelvra-capture-full".into()).spawn(move || {
        media::init_worker();
        let decoded = if media::is_video(&path) {
            media::shell_thumbnail(&path, 1280).map(|(b, w, h)| (b, w, h, (w, h)))
        } else {
            media::decode(&crate::editor::export_for(&path), media::Target::Budget(FULL_BUDGET))
        };
        if let Some((bgra, width, height, full)) = decoded {
            if FULL_GEN.load(Ordering::SeqCst) == gen {
                post(hwnd, WM_APP_FULL, Decoded { gen, path, bgra, width, height, full, duration: None });
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------------------------
// Entry points from the tray host.

/// Opens the window, or brings it to the front.
pub fn open() {
    show(None);
}

/// Opens the window on Settings.
pub fn open_settings() {
    show(Some(View::Settings));
}

fn show(view: Option<View>) {
    let existing = STATE.with(|s| s.borrow().as_ref().map(|st| st.hwnd));
    let hwnd = match existing {
        Some(h) => {
            rescan(false);
            h
        }
        None => match create() {
            Ok(h) => h,
            Err(e) => return crate::notify("KELVRA Capture", &e),
        },
    };
    if let Some(v) = view {
        with_state(|st| st.view = v);
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    redraw_window();
}

/// Reloads the folders after a capture or a settings change. `select_newest` puts the cursor on the newest capture.
pub fn refresh(select_newest: bool) {
    rescan(select_newest);
}

/// A capture could not be saved. It is kept in memory so Retry or "Use the Windows Screenshots folder" can save it.
pub fn save_failed(_error: &str, snip: crate::overlay::Snip) {
    PENDING.with(|p| *p.borrow_mut() = Some(snip));
    redraw_window();
}

thread_local! {
    /// The last capture that could not be saved, kept in memory (window open or not) until Retry or "Use the Windows
    /// Screenshots folder" saves it.
    static PENDING: RefCell<Option<crate::overlay::Snip>> = const { RefCell::new(None) };
}

pub fn capture_finished() {
    let hwnd = with_state(|st| std::mem::take(&mut st.hidden_for_capture).then_some(st.hwnd)).flatten();
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// The shortcut editor's key recording finished. `None` means it was cancelled.
pub fn keys_recorded(combo: Option<Combo>) {
    let Some(action) = with_state(|st| st.recording.take()).flatten() else { return };
    let Some(combo) = combo else {
        toast("Shortcut unchanged.");
        return;
    };
    match try_bind(action, combo) {
        Ok(()) => {
            with_state(|st| {
                st.tested.remove(&action);
            });
            toast(format!("{} now uses {}.", action.label(), combo.display()));
        }
        Err(e) => toast(e),
    }
}

/// A shortcut test arrived.
pub fn keys_tested(action: Action) {
    with_state(|st| {
        st.testing = None;
        st.tested.insert(action);
    });
    toast(format!("{} works.", action.label()));
}

/// Validates and saves a new binding. The previous binding stays when anything fails.
fn try_bind(action: Action, combo: Combo) -> Result<(), String> {
    if let Some(why) = keys::rejected(&combo) {
        return Err(format!("{} was not used: {why}", combo.display()));
    }
    let saved = crate::settings().bindings;
    if let Some(other) = keys::taken_by(&saved, &combo, action) {
        return Err(format!("{} is already used for \"{}\". Clear it there first.", combo.display(), other.label()));
    }
    let current = keys::effective(&saved)[action.index()].1;
    if current != Some(combo) && hook::registered_elsewhere(&combo) {
        return Err(format!("{} is registered by Windows or another app. The previous shortcut is kept.", combo.display()));
    }
    crate::update_settings(|s| {
        s.bindings.insert(action.id().to_string(), combo.display());
    });
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Window.

/// Test mode: renders the window, never shown, to a PNG at `width` x `height` client pixels. `mode` is `grid`, `list`
/// or `viewer` (the Viewer on the first capture). Used to check layouts against a fixture folder without putting a
/// window on the user's screen.
pub fn render_to_png(out: &Path, width: i32, height: i32, mode: &str, scroll: i32) -> Result<(), String> {
    let hwnd = create_window(false)?;
    unsafe {
        let mut wr = RECT { left: 0, top: 0, right: width, bottom: height };
        let _ = AdjustWindowRectEx(&mut wr, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE::default());
        let _ = SetWindowPos(hwnd, None, -32000, -32000, wr.right - wr.left, wr.bottom - wr.top, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    with_state(|st| {
        st.list_mode = mode == "list";
        if mode.starts_with("settings") {
            st.view = View::Settings;
            st.setup_ran = mode == "settings-setup";
            st.scroll[1] = scroll;
        } else {
            st.scroll[0] = scroll;
        }
    });
    let pump = |done: &dyn Fn() -> bool| {
        let start = Instant::now();
        while start.elapsed().as_secs() < 20 && !done() {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    };
    pump(&|| with_state(|st| st.items.iter().all(|it| it.thumb.is_some() || it.failed)).unwrap_or(true));
    if mode.starts_with("viewer") {
        with_state(|st| {
            // viewer-long opens the tallest capture, to check Fit Width and the minimap.
            let pick = if mode == "viewer-long" {
                st.visible.iter().copied().max_by(|&a, &b| {
                    let r = |i: usize| st.items[i].size.map(|(w, h)| h as f64 / w as f64).unwrap_or(0.0);
                    r(a).total_cmp(&r(b))
                })
            } else {
                st.visible.first().copied()
            };
            if let Some(i) = pick {
                open_viewer(st, i);
            }
        });
        pump(&|| with_state(|st| st.full.is_some()).unwrap_or(true));
    }
    let dib = Dib::new(width, height).ok_or("No memory for the render.")?;
    with_state(|st| paint(st, dib.dc));
    let len = (width * height * 4) as usize;
    let px = unsafe { std::slice::from_raw_parts(dib.bits, len) }.to_vec();
    let png = save::encode_png(&px, width as u32, height as u32)?;
    std::fs::write(out, png).map_err(|e| e.to_string())?;
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    Ok(())
}

fn create() -> Result<HWND, String> {
    create_window(true)
}

fn create_window(visible: bool) -> Result<HWND, String> {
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
            lpszClassName: w!("KelvraCaptureLibrary"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("KelvraCaptureLibrary"),
            w!("KELVRA Capture"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1180,
            760,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The KELVRA Capture window could not open: {e}"))?;

        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        let caption = gdi::BG_SIDEBAR.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
        let text = gdi::TEXT.0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, &text as *const _ as *const _, 4);

        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi > 0 { dpi as f64 / 96.0 } else { 1.0 };
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let work = crate::screen::work_area_near(cursor);
        let (ww, wh) = (((1180.0 * scale) as i32).min(work.right - work.left), ((780.0 * scale) as i32).min(work.bottom - work.top));
        let x = work.left + (work.right - work.left - ww) / 2;
        let y = work.top + (work.bottom - work.top - wh) / 2;
        let _ = SetWindowPos(hwnd, None, x, y, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);

        let s = crate::settings();
        STATE.with(|st| {
            *st.borrow_mut() = Some(State {
                hwnd,
                scale,
                fonts: Fonts::new(scale),
                icon: crate::load_icon((24.0 * scale).round() as i32),
                view: View::Library,
                save_folder: crate::folder(&s),
                items: Vec::new(),
                visible: Vec::new(),
                filter: Filter::All,
                query: String::new(),
                search_focus: false,
                list_mode: s.library_view == "list",
                current: None,
                selected: HashSet::new(),
                anchor: None,
                hover: None,
                focus: None,
                press: None,
                hits: Vec::new(),
                scroll: [0, 0],
                content_h: [0, 0],
                viewport: RECT::default(),
                track: RECT::default(),
                thumb_rect: RECT::default(),
                scroll_drag: None,
                tiles: Vec::new(),
                full: None,
                full_req: None,
                zoom: Zoom::Fit,
                pan: (0.0, 0.0),
                pan_drag: None,
                rail: true,
                image_area: RECT::default(),
                shown: (0.0, 0.0),
                minimap_rect: RECT::default(),
                confirm: None,
                toast: None,
                hidden_for_capture: false,
                sizing: false,
                tracking: false,
                recording: None,
                testing: None,
                tested: HashSet::new(),
                setup_ran: false,
                pending_action: None,
            })
        });
        rescan(false);
        if visible {
            // The first ShowWindow in a process may take the launcher's show state; the second always shows it.
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(hwnd)
    }
}

fn rescan(select_newest: bool) {
    let job = with_state(|st| {
        let s = crate::settings();
        st.save_folder = crate::folder(&s);
        let shots = save::screenshots_folder();
        let (files, _) = scan(&crate::library_folders(&s), shots.as_deref(), s.import_windows_screenshots, MAX_ITEMS);
        let mut old: Vec<Item> = std::mem::take(&mut st.items);
        let keep = st.current.and_then(|i| old.get(i)).map(|it| it.path.clone());
        for (path, modified, bytes, imported) in files {
            let reuse = old.iter().position(|it| it.path == path && it.modified == modified && it.bytes == bytes);
            let item = match reuse {
                Some(i) => {
                    let mut it = old.swap_remove(i);
                    it.imported = imported;
                    it
                }
                None => {
                    let video = media::is_video(&path);
                    let size = if video { None } else { media::dimensions(&path) };
                    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    Item { path, name, modified, bytes, size, thumb: None, failed: false, video, imported, duration: None }
                }
            };
            st.items.push(item);
        }
        let paths: HashSet<PathBuf> = st.items.iter().map(|it| it.path.clone()).collect();
        st.selected.retain(|p| paths.contains(p));
        st.current = if select_newest && !st.items.is_empty() { Some(0) } else { keep.and_then(|p| st.items.iter().position(|it| it.path == p)) };
        if select_newest {
            st.scroll[0] = 0;
        }
        rebuild_visible(st);
        if st.view == View::Viewer && st.current.is_none() {
            st.view = View::Library;
        }
        let todo: Vec<PathBuf> = st.items.iter().filter(|it| it.thumb.is_none() && !it.failed).map(|it| it.path.clone()).collect();
        unsafe {
            let _ = InvalidateRect(Some(st.hwnd), None, false);
        }
        let pictures: Vec<PathBuf> = st.items.iter().filter(|it| !it.video).map(|it| it.path.clone()).collect();
        (st.hwnd, todo, st.px(360) as u32, pictures)
    });
    if let Some((hwnd, todo, max, pictures)) = job {
        load_thumbs(hwnd, todo, max);
        // Text search: read new captures in the background (already-read files are skipped).
        crate::ocr::index_in_background(pictures);
    }
}

fn redraw_window() {
    with_state(|st| unsafe {
        let _ = InvalidateRect(Some(st.hwnd), None, false);
    });
}

fn toast(msg: impl Into<String>) {
    let hwnd = with_state(|st| {
        st.toast = Some((msg.into(), Instant::now()));
        st.hwnd
    });
    if let Some(hwnd) = hwnd {
        unsafe {
            SetTimer(Some(hwnd), TIMER_TOAST, 3200, None);
        }
        redraw_window();
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Drawing helpers.

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Primary,
    Secondary,
    Ghost,
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

fn inside(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

const LEFT_LINE: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_SINGLELINE.0 | DT_VCENTER.0 | DT_END_ELLIPSIS.0 | DT_NOPREFIX.0);
const RIGHT_LINE: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_RIGHT.0 | DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0);
const CENTER_LINE: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0);
const WRAP: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_WORDBREAK.0 | DT_NOPREFIX.0);

fn blit(dc: HDC, dib: &Dib, dest: RECT, src: RECT) {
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

fn blit_fit(dc: HDC, dib: &Dib, area: RECT) {
    let r = fit(area, dib.width, dib.height);
    blit(dc, dib, r, rect(0, 0, dib.width, dib.height));
}

fn focus_ring(st: &State, dc: HDC, r: RECT, hit: Hit, radius: i32) {
    if st.focus == Some(hit) {
        let g = st.px(3);
        gdi::rounded_border(dc, rect(r.left - g, r.top - g, r.right + g, r.bottom + g), gdi::ACCENT, st.px(2).max(2), radius + g * 2);
    }
}

fn button_w(st: &State, dc: HDC, label: &str, kind: Kind) -> i32 {
    let font = if kind == Kind::Primary { st.fonts.body_b } else { st.fonts.body };
    gdi::measure(dc, label, font).0 + st.px(28)
}

/// A text button at (x, y). Returns its width.
fn button(st: &mut State, dc: HDC, x: i32, y: i32, label: &str, hit: Hit, kind: Kind, right_align: bool) -> i32 {
    let font = if kind == Kind::Primary { st.fonts.body_b } else { st.fonts.body };
    let w = button_w(st, dc, label, kind);
    let h = st.px(36);
    let left = if right_align { x - w } else { x };
    let r = rect(left, y, left + w, y + h);
    let hovered = st.hover == Some(hit);
    let radius = st.px(8);
    let (fill, color) = match kind {
        Kind::Primary => (if hovered { gdi::ACCENT_HOVER } else { gdi::ACCENT }, gdi::BG_PANEL),
        Kind::Secondary => (if hovered { gdi::BG_HOVER } else { gdi::BG_ELEVATED }, gdi::TEXT),
        Kind::Ghost => (gdi::BG_HOVER, if hovered { gdi::TEXT } else { gdi::TEXT_2 }),
    };
    if kind != Kind::Ghost || hovered {
        gdi::rounded(dc, r, fill, fill, radius);
    }
    gdi::text(dc, label, r, color, font, CENTER_LINE);
    focus_ring(st, dc, r, hit, radius);
    st.hits.push((r, hit));
    w
}

/// A chip: a small pill that shows a choice, active or not.
fn chip(st: &mut State, dc: HDC, x: i32, y: i32, label: &str, hit: Hit, on: bool) -> i32 {
    let font = if on { st.fonts.small_b } else { st.fonts.small };
    let w = gdi::measure(dc, label, font).0 + st.px(24);
    let r = rect(x, y, x + w, y + st.px(30));
    let fill = if on { gdi::BG_ACTIVE } else if st.hover == Some(hit) { gdi::BG_HOVER } else { gdi::BG_SIDEBAR };
    gdi::rounded(dc, r, fill, if on { gdi::ACCENT } else { fill }, r.bottom - r.top);
    gdi::text(dc, label, r, if on { gdi::TEXT } else { gdi::TEXT_2 }, font, CENTER_LINE);
    focus_ring(st, dc, r, hit, r.bottom - r.top);
    st.hits.push((r, hit));
    w
}

fn switch(st: &State, dc: HDC, right: i32, cy: i32, on: bool) {
    let (w, h) = (st.px(36), st.px(20));
    let track = rect(right - w, cy - h / 2, right, cy + h / 2);
    let color = if on { gdi::ACCENT } else { gdi::BG_ACTIVE };
    gdi::rounded(dc, track, color, color, h);
    let k = h - st.px(6);
    let kx = if on { track.right - st.px(3) - k } else { track.left + st.px(3) };
    let knob = rect(kx, track.top + st.px(3), kx + k, track.top + st.px(3) + k);
    let kc = if on { gdi::BG_PANEL } else { gdi::TEXT_2 };
    gdi::rounded(dc, knob, kc, kc, k);
}

/// A status dot followed by its label. Returns the width used.
fn status(st: &State, dc: HDC, x: i32, cy: i32, color: COLORREF, label: &str) -> i32 {
    let d = st.px(8);
    gdi::rounded(dc, rect(x, cy - d / 2, x + d, cy + d / 2), color, color, d);
    let (tw, _) = gdi::measure(dc, label, st.fonts.small);
    gdi::text(dc, label, rect(x + d + st.px(8), cy - st.px(10), x + d + st.px(8) + tw + 2, cy + st.px(10)), gdi::TEXT_2, st.fonts.small, LEFT_LINE);
    d + st.px(8) + tw
}

fn paint(st: &mut State, dc: HDC) {
    let mut cr = RECT::default();
    unsafe {
        let _ = GetClientRect(st.hwnd, &mut cr);
    }
    let (w, h) = (cr.right, cr.bottom);
    if w <= 0 || h <= 0 {
        return;
    }
    let Some(back) = Dib::new(w, h) else { return };
    let b = back.dc;
    st.hits.clear();
    gdi::fill(b, cr, gdi::BG_CANVAS);
    if st.view == View::Viewer {
        paint_viewer(st, b, cr);
    } else {
        let sb = st.px(SIDEBAR_W).min(w / 3);
        let main = rect(sb, 0, w, h);
        match st.view {
            View::Settings => paint_settings(st, b, main),
            _ => paint_library(st, b, main),
        }
        paint_sidebar(st, b, rect(0, 0, sb, h));
    }
    paint_toast(st, b, cr);
    if st.confirm.is_some() {
        paint_confirm(st, b, cr);
    }
    unsafe {
        let _ = BitBlt(dc, 0, 0, w, h, Some(b), 0, 0, SRCCOPY);
    }
}

fn paint_sidebar(st: &mut State, dc: HDC, area: RECT) {
    gdi::fill(dc, area, gdi::BG_SIDEBAR);
    let x = st.px(20);
    let icon = st.px(24);
    unsafe {
        let _ = DrawIconEx(dc, x, st.px(24), st.icon, icon, icon, 0, None, DI_NORMAL);
    }
    gdi::text(dc, "KELVRA Capture", rect(x + icon + st.px(12), st.px(20), area.right - st.px(12), st.px(52)), gdi::TEXT, st.fonts.body_b, LEFT_LINE);

    // Capture: the primary action, then the other modes.
    let mut y = st.px(76);
    let full_w = area.right - st.px(24);
    let r = rect(st.px(12), y, st.px(12) + full_w, y + st.px(40));
    let hovered = st.hover == Some(Hit::Capture(Action::Region));
    let fill = if hovered { gdi::ACCENT_HOVER } else { gdi::ACCENT };
    gdi::rounded(dc, r, fill, fill, st.px(8));
    gdi::text(dc, "New capture", rect(r.left + st.px(14), r.top, r.right - st.px(14), r.bottom), gdi::BG_PANEL, st.fonts.body_b, LEFT_LINE);
    let bindings = keys::effective(&crate::settings().bindings);
    if let Some(c) = bindings[Action::Region.index()].1 {
        gdi::text(dc, &c.display(), rect(r.left + st.px(14), r.top, r.right - st.px(14), r.bottom), gdi::BG_PANEL, st.fonts.mono, RIGHT_LINE);
    }
    focus_ring(st, dc, r, Hit::Capture(Action::Region), st.px(8));
    st.hits.push((r, Hit::Capture(Action::Region)));
    y += st.px(48);
    let recording = crate::record::is_recording();
    let rec_label = if recording { "Stop recording" } else { "Record screen" };
    let entries: [(Option<&str>, Action, &str); 8] = [
        (None, Action::Fullscreen, "Full screen"),
        (None, Action::Window, "Active window"),
        (None, Action::Freeform, "Freeform"),
        (None, Action::RepeatRegion, "Repeat last region"),
        (None, Action::Delayed, "In 3 seconds"),
        (Some("Record"), Action::Record, rec_label),
        (Some("Tools"), Action::ColorPicker, "Colour picker"),
        (None, Action::Ruler, "Ruler"),
    ];
    for (heading, a, label) in entries {
        if let Some(h) = heading {
            y += st.px(10);
            gdi::text(dc, h, rect(st.px(26), y, area.right - st.px(12), y + st.px(20)), gdi::TEXT_3, st.fonts.small_b, LEFT_LINE);
            y += st.px(24);
        }
        let r = rect(st.px(12), y, area.right - st.px(12), y + st.px(32));
        if a == Action::Record && recording {
            let d = st.px(8);
            let cy = (r.top + r.bottom) / 2;
            gdi::rounded(dc, rect(r.right - st.px(18), cy - d / 2, r.right - st.px(18) + d, cy + d / 2), gdi::STATUS_ERROR, gdi::STATUS_ERROR, d);
        }
        let hit = Hit::Capture(a);
        if st.hover == Some(hit) {
            gdi::rounded(dc, r, gdi::BG_HOVER, gdi::BG_HOVER, st.px(6));
        }
        let tr = rect(r.left + st.px(14), r.top, r.right - st.px(10), r.bottom);
        gdi::text(dc, label, tr, if a == Action::Record && recording { gdi::TEXT } else { gdi::TEXT_2 }, st.fonts.body, LEFT_LINE);
        if a == Action::Record && recording {
            // The dot already says it is live; no shortcut text beside it.
        } else if let Some(c) = bindings[a.index()].1 {
            gdi::text(dc, &c.display(), tr, gdi::TEXT_3, st.fonts.mono, RIGHT_LINE);
        }
        focus_ring(st, dc, r, hit, st.px(6));
        st.hits.push((r, hit));
        y += st.px(34);
    }

    y += st.px(16);
    gdi::fill(dc, rect(st.px(20), y, area.right - st.px(20), y + 1), gdi::LINE);
    y += st.px(16);
    let count = st.items.len();
    for (view, label) in [(View::Library, "Library"), (View::Settings, "Settings")] {
        let r = rect(st.px(12), y, area.right - st.px(12), y + st.px(36));
        let hit = Hit::Nav(view);
        let active = st.view == view;
        if active {
            gdi::rounded(dc, r, gdi::BG_ACTIVE, gdi::BG_ACTIVE, st.px(8));
        } else if st.hover == Some(hit) {
            gdi::rounded(dc, r, gdi::BG_HOVER, gdi::BG_HOVER, st.px(8));
        }
        let tr = rect(r.left + st.px(14), r.top, r.right - st.px(12), r.bottom);
        gdi::text(dc, label, tr, if active { gdi::TEXT } else { gdi::TEXT_2 }, if active { st.fonts.body_b } else { st.fonts.body }, LEFT_LINE);
        if view == View::Library && count > 0 {
            gdi::text(dc, &count.to_string(), tr, gdi::TEXT_3, st.fonts.mono, RIGHT_LINE);
        }
        focus_ring(st, dc, r, hit, st.px(8));
        st.hits.push((r, hit));
        y += st.px(40);
    }

    // Where captures go, and whether saving works. Left out when the window is too short for it.
    let bottom = area.bottom - st.px(20);
    let line = st.px(18);
    if bottom - line * 3 < y + st.px(8) {
        return;
    }
    let save_err = crate::save_error();
    let label = if save_err.is_some() { "Saving failed" } else { "Saving to" };
    gdi::text(dc, label, rect(x, bottom - line * 3, area.right - st.px(12), bottom - line * 2), if save_err.is_some() { gdi::STATUS_ERROR } else { gdi::TEXT_3 }, st.fonts.small_b, LEFT_LINE);
    let path = st.save_folder.display().to_string();
    gdi::text(dc, &path, rect(x, bottom - line * 2, area.right - st.px(12), bottom - line), gdi::TEXT_2, st.fonts.mono, DRAW_TEXT_FORMAT(LEFT_LINE.0 | DT_PATH_ELLIPSIS.0));
    let hint = if crate::settings().folder.trim().is_empty() { "Windows Screenshots folder" } else { "Custom folder" };
    gdi::text(dc, hint, rect(x, bottom - line, area.right - st.px(12), bottom), gdi::TEXT_3, st.fonts.small, LEFT_LINE);
}

fn paint_scrollbar(st: &mut State, dc: HDC, main: RECT) {
    let vi = st.scroll_index();
    let view_h = st.viewport.bottom - st.viewport.top;
    let content = st.content_h[vi];
    st.track = RECT::default();
    st.thumb_rect = RECT::default();
    if content <= view_h || view_h <= 0 {
        return;
    }
    let track = rect(main.right - st.px(12), st.viewport.top + st.px(4), main.right - st.px(4), st.viewport.bottom - st.px(4));
    let th_total = track.bottom - track.top;
    let thumb_h = (th_total as i64 * view_h as i64 / content as i64).max(st.px(32) as i64) as i32;
    let max_scroll = content - view_h;
    let top = track.top + ((th_total - thumb_h) as i64 * st.scroll[vi] as i64 / max_scroll.max(1) as i64) as i32;
    let thumb = rect(track.left + st.px(2), top, track.right - st.px(2), top + thumb_h);
    let active = st.hover == Some(Hit::Scroll) || st.scroll_drag.is_some();
    let color = if active { gdi::BORDER } else { gdi::BG_ACTIVE };
    gdi::rounded(dc, thumb, color, color, st.px(6));
    st.track = track;
    st.thumb_rect = thumb;
    st.hits.push((rect(track.left - st.px(4), thumb.top, main.right, thumb.bottom), Hit::Scroll));
}

fn clamp_scroll(st: &mut State) {
    let vi = st.scroll_index();
    let view_h = st.viewport.bottom - st.viewport.top;
    let max = (st.content_h[vi] - view_h).max(0);
    st.scroll[vi] = st.scroll[vi].clamp(0, max);
}

fn paint_library(st: &mut State, dc: HDC, main: RECT) {
    let pad = st.px(PAD);
    let gap = st.px(GAP);
    st.viewport = rect(main.left, st.px(HEADER_H), main.right, main.bottom);
    let avail = (main.right - main.left - pad * 2).max(st.px(COL_MIN));
    let origin_x = main.left + pad;
    let fav: HashSet<String> = crate::settings().favorites.into_iter().collect();

    if st.list_mode {
        let row_h = st.px(64);
        st.tiles = (0..st.visible.len()).map(|i| rect(0, i as i32 * row_h, avail, i as i32 * row_h + row_h - st.px(4))).collect();
        st.content_h[0] = st.visible.len() as i32 * row_h + pad;
    } else {
        let cols = layout::columns(avail, st.px(COL_MIN), gap);
        let col_w = (avail - gap * (cols as i32 - 1)) / cols as i32;
        let tiles: Vec<Tile> = st
            .visible
            .iter()
            .map(|&i| {
                let it = &st.items[i];
                let (w, h) = it.size.or(it.thumb.as_ref().map(|t| (t.width as u32, t.height as u32))).unwrap_or((16, 10));
                let ratio = h as f64 / w as f64;
                Tile { ratio, span: layout::span_for(ratio, cols) }
            })
            .collect();
        let (rects, total) = layout::masonry(&tiles, cols, col_w, gap, st.px(CAPTION), st.px(48), 4.0);
        st.tiles = rects;
        st.content_h[0] = total + st.px(8) + pad;
    }
    clamp_scroll(st);
    let top0 = st.viewport.top + st.px(8) - st.scroll[0];

    for (pos, &i) in st.visible.clone().iter().enumerate() {
        let t = st.tiles[pos];
        let r = rect(origin_x + t.left, top0 + t.top, origin_x + t.right, top0 + t.bottom);
        let full = if st.list_mode { r } else { rect(r.left, r.top, r.right, r.bottom + st.px(CAPTION)) };
        if full.bottom < st.viewport.top || full.top > st.viewport.bottom {
            continue;
        }
        let hit = Hit::Tile(pos);
        let it = &st.items[i];
        let selected = st.selected.contains(&it.path);
        let is_current = st.current == Some(i);
        let hovered = st.hover == Some(hit);
        let is_fav = fav.contains(&it.path.display().to_string());
        let meta = {
            let mut parts: Vec<String> = Vec::new();
            if let Some((w, h)) = it.size {
                parts.push(format!("{w} x {h}"));
            }
            if let Some(d) = it.duration {
                parts.push(media::format_duration(d));
            }
            parts.push(format_bytes(it.bytes));
            parts.join("  \u{00B7}  ")
        };
        let mut badges: Vec<&str> = Vec::new();
        if it.video {
            badges.push("Video");
        }
        if it.imported {
            badges.push("Imported");
        }
        if is_fav {
            badges.push("Favorite");
        }
        if st.list_mode {
            let fill = if selected || is_current || hovered { gdi::BG_ELEVATED } else { gdi::BG_CANVAS };
            gdi::rounded(dc, r, fill, fill, st.px(8));
            let thumb_box = rect(r.left + st.px(8), r.top + st.px(6), r.left + st.px(104), r.bottom - st.px(6));
            gdi::rounded(dc, thumb_box, gdi::BG_SIDEBAR, gdi::BG_SIDEBAR, st.px(6));
            if let Some(th) = &it.thumb {
                blit_fit(dc, th, rect(thumb_box.left + 2, thumb_box.top + 2, thumb_box.right - 2, thumb_box.bottom - 2));
            }
            let tx = thumb_box.right + st.px(16);
            let badge_text = badges.join("  ");
            let badge_w = if badge_text.is_empty() { 0 } else { gdi::measure(dc, &badge_text, st.fonts.small).0 + st.px(32) };
            let text_right = r.right - st.px(16) - badge_w;
            gdi::text(dc, &it.name, rect(tx, r.top + st.px(8), text_right, r.top + st.px(32)), gdi::TEXT, st.fonts.body, LEFT_LINE);
            gdi::text(dc, &format!("{}  \u{00B7}  {meta}", when(it.modified)), rect(tx, r.top + st.px(32), text_right, r.bottom - st.px(8)), gdi::TEXT_3, st.fonts.mono, LEFT_LINE);
            gdi::text(dc, &badge_text, rect(text_right, r.top, r.right - st.px(16), r.bottom), gdi::TEXT_2, st.fonts.small, RIGHT_LINE);
            if it.thumb.is_none() && it.failed {
                gdi::text(dc, "No preview", thumb_box, gdi::TEXT_3, st.fonts.small, CENTER_LINE);
            }
            if selected {
                gdi::rounded_border(dc, r, gdi::ACCENT, st.px(2).max(2), st.px(8));
            }
        } else {
            let fill = if hovered || is_current { gdi::BG_ELEVATED } else { gdi::BG_SIDEBAR };
            gdi::rounded(dc, r, fill, fill, st.px(8));
            let inner = rect(r.left + st.px(6), r.top + st.px(6), r.right - st.px(6), r.bottom - st.px(6));
            match (&it.thumb, it.failed) {
                (Some(th), _) => blit_fit(dc, th, inner),
                (None, true) => {
                    gdi::text(dc, "Preview not available", inner, gdi::TEXT_3, st.fonts.small, CENTER_LINE);
                }
                _ => {}
            }
            if it.video {
                // A plain duration label on the poster, bottom right.
                if let Some(d) = it.duration {
                    let label = media::format_duration(d);
                    let (tw, _) = gdi::measure(dc, &label, st.fonts.mono);
                    let b = rect(inner.right - tw - st.px(16), inner.bottom - st.px(24), inner.right - st.px(4), inner.bottom - st.px(4));
                    gdi::rounded(dc, b, gdi::BG_PANEL, gdi::BG_PANEL, st.px(4));
                    gdi::text(dc, &label, b, gdi::TEXT, st.fonts.mono, CENTER_LINE);
                }
            }
            if selected || is_current {
                let color = if selected { gdi::ACCENT } else { gdi::BORDER };
                gdi::rounded_border(dc, r, color, st.px(2).max(2), st.px(8));
            }
            let cap = rect(r.left + st.px(2), r.bottom + st.px(6), r.right, r.bottom + st.px(24));
            gdi::text(dc, &when(it.modified), cap, if selected { gdi::TEXT } else { gdi::TEXT_2 }, st.fonts.small, LEFT_LINE);
            if !badges.is_empty() {
                gdi::text(dc, &badges.join("  "), cap, gdi::TEXT_3, st.fonts.small, RIGHT_LINE);
            }
            gdi::text(dc, &meta, rect(r.left + st.px(2), r.bottom + st.px(24), r.right, r.bottom + st.px(40)), gdi::TEXT_3, st.fonts.mono, LEFT_LINE);
        }
        let clipped = rect(full.left, full.top.max(st.viewport.top), full.right, full.bottom.min(st.viewport.bottom));
        if clipped.bottom > clipped.top {
            st.hits.push((clipped, hit));
        }
    }

    // Header: title, toolbar, filters and search. Drawn over the grid so tiles scroll under it.
    gdi::fill(dc, rect(main.left, 0, main.right, st.px(HEADER_H)), gdi::BG_CANVAS);
    if st.scroll[0] > 0 {
        gdi::fill(dc, rect(main.left, st.px(HEADER_H) - 1, main.right, st.px(HEADER_H)), gdi::LINE);
    }
    gdi::text(dc, "Library", rect(main.left + pad, st.px(22), main.right - pad, st.px(52)), gdi::TEXT, st.fonts.title, LEFT_LINE);
    let n = st.visible.len();
    let subtitle = if st.items.is_empty() {
        "No captures yet".to_string()
    } else if n == st.items.len() {
        format!("{n} captures")
    } else {
        format!("{n} of {} captures", st.items.len())
    };
    gdi::text(dc, &subtitle, rect(main.left + pad, st.px(52), main.left + pad + st.px(240), st.px(72)), gdi::TEXT_3, st.fonts.small, LEFT_LINE);

    let ty = st.px(26);
    let mut right = main.right - pad;
    right -= button(st, dc, right, ty, "Open folder", Hit::OpenFolder, Kind::Secondary, true) + st.px(8);
    right -= button(st, dc, right, ty, "Refresh", Hit::Refresh, Kind::Ghost, true) + st.px(16);
    // Grid / list.
    let lw = chip(st, dc, right - st.px(60), ty + st.px(3), "List", Hit::ListMode(true), st.list_mode);
    chip(st, dc, right - st.px(60) - st.px(8) - st.px(56), ty + st.px(3), "Grid", Hit::ListMode(false), !st.list_mode);
    let _ = lw;

    // Filters and search on the second row, or the selection bar when something is selected.
    let ry = st.px(92);
    if !st.selected.is_empty() {
        let count = st.selected.len();
        let bar = rect(main.left + pad - st.px(8), ry - st.px(6), main.right - pad + st.px(8), ry + st.px(42));
        gdi::rounded(dc, bar, gdi::BG_ELEVATED, gdi::BG_ELEVATED, st.px(8));
        gdi::text(dc, &format!("{count} selected"), rect(bar.left + st.px(16), bar.top, bar.left + st.px(140), bar.bottom), gdi::TEXT, st.fonts.body_b, LEFT_LINE);
        let mut x = bar.left + st.px(140);
        let by = ry;
        let pictures = st.targets().iter().filter(|p| media::is_picture(p)).count();
        if count == 2 && pictures == 2 {
            x += button(st, dc, x, by, "Compare", Hit::Act(Act::Compare), Kind::Secondary, false) + st.px(4);
        }
        if count == 1 && pictures == 1 {
            x += button(st, dc, x, by, "Edit", Hit::Act(Act::Edit), Kind::Ghost, false) + st.px(4);
        }
        if count == 1 {
            x += button(st, dc, x, by, "Copy image", Hit::Act(Act::CopyImage), Kind::Ghost, false) + st.px(4);
        }
        x += button(st, dc, x, by, if count == 1 { "Copy file" } else { "Copy files" }, Hit::Act(Act::CopyFile), Kind::Ghost, false) + st.px(4);
        x += button(st, dc, x, by, if count == 1 { "Copy path" } else { "Copy paths" }, Hit::Act(Act::CopyPath), Kind::Ghost, false) + st.px(4);
        if count == 1 {
            x += button(st, dc, x, by, "Show in folder", Hit::Act(Act::Show), Kind::Ghost, false) + st.px(4);
        }
        x += button(st, dc, x, by, "Favorite", Hit::Act(Act::Favorite), Kind::Ghost, false) + st.px(4);
        button(st, dc, x, by, "Delete", Hit::Act(Act::Delete), Kind::Ghost, false);
        button(st, dc, bar.right - st.px(8), by, "Clear", Hit::ClearSelection, Kind::Ghost, true);
    } else {
        let mut x = main.left + pad;
        for (f, label) in [(Filter::All, "All"), (Filter::Screenshots, "Screenshots"), (Filter::Videos, "Videos"), (Filter::Favorites, "Favorites")] {
            x += chip(st, dc, x, ry + st.px(3), label, Hit::Filter(f), st.filter == f) + st.px(8);
        }
        // Search field.
        let sw = st.px(280).min(main.right - pad - x - st.px(16));
        if sw > st.px(120) {
            let r = rect(main.right - pad - sw, ry, main.right - pad, ry + st.px(36));
            let focused = st.search_focus;
            let fill = if focused { gdi::BG_ELEVATED } else { gdi::BG_SIDEBAR };
            gdi::rounded(dc, r, fill, if focused { gdi::ACCENT } else { fill }, st.px(8));
            let tr = rect(r.left + st.px(12), r.top, r.right - st.px(12), r.bottom);
            if st.query.is_empty() && !focused {
                gdi::text(dc, "Search by file name  (Ctrl+F)", tr, gdi::TEXT_3, st.fonts.body, LEFT_LINE);
            } else {
                gdi::text(dc, &st.query, tr, gdi::TEXT, st.fonts.body, LEFT_LINE);
                if focused {
                    let (qw, _) = gdi::measure(dc, &st.query, st.fonts.body);
                    let cx = (tr.left + qw + 1).min(tr.right);
                    gdi::fill(dc, rect(cx, r.top + st.px(9), cx + st.px(1).max(1), r.bottom - st.px(9)), gdi::TEXT);
                }
            }
            focus_ring(st, dc, r, Hit::Search, st.px(8));
            st.hits.push((r, Hit::Search));
        }
    }

    if let Some(err) = crate::save_error() {
        save_banner(st, dc, main, &err);
    }

    if st.visible.is_empty() {
        let cy = (st.viewport.top + main.bottom) / 2 - st.px(40);
        let (title, hint) = if st.items.is_empty() {
            ("No captures yet", "Press PrtScn anywhere, or choose New capture.".to_string())
        } else {
            ("Nothing matches", "Change the filter or the search.".to_string())
        };
        gdi::text(dc, title, rect(main.left, cy - st.px(16), main.right, cy + st.px(14)), gdi::TEXT, st.fonts.body_b, CENTER_LINE);
        gdi::text(dc, &hint, rect(main.left, cy + st.px(14), main.right, cy + st.px(36)), gdi::TEXT_3, st.fonts.small, CENTER_LINE);
    }
    paint_scrollbar(st, dc, main);
}

/// Shown when the save folder failed: the problem, Retry, and a way back to the Windows Screenshots folder.
fn save_banner(st: &mut State, dc: HDC, main: RECT, err: &str) {
    let pad = st.px(PAD);
    let r = rect(main.left + pad - st.px(8), main.bottom - st.px(84), main.right - pad + st.px(8), main.bottom - st.px(20));
    gdi::rounded(dc, r, gdi::BG_ELEVATED, gdi::STATUS_ERROR, st.px(8));
    let has_pending = PENDING.with(|p| p.borrow().is_some());
    let msg = if has_pending { format!("The last capture was not saved. {err}") } else { format!("Saving failed. {err}") };
    let bx = r.right - st.px(12);
    let w1 = button_w(st, dc, "Use the Windows Screenshots folder", Kind::Secondary);
    let w2 = button_w(st, dc, "Retry", Kind::Secondary);
    gdi::text(dc, &msg, rect(r.left + st.px(16), r.top + st.px(8), bx - w1 - w2 - st.px(24), r.bottom - st.px(8)), gdi::TEXT, st.fonts.small, DRAW_TEXT_FORMAT(WRAP.0 | DT_END_ELLIPSIS.0));
    let by = r.top + (r.bottom - r.top - st.px(36)) / 2;
    button(st, dc, bx, by, "Use the Windows Screenshots folder", Hit::SaveToDefault, Kind::Secondary, true);
    button(st, dc, bx - w1 - st.px(8), by, "Retry", Hit::RetrySave, Kind::Secondary, true);
}

// ---------------------------------------------------------------------------------------------------------------
// Viewer.

fn ensure_full(st: &mut State) {
    let Some(it) = st.current_item() else { return };
    let path = it.path.clone();
    let loaded = st.full.as_ref().map(|f| f.path == path).unwrap_or(false);
    if !loaded && st.full_req.as_ref() != Some(&path) {
        st.full_req = Some(path.clone());
        load_full(st.hwnd, path);
    }
}

fn open_viewer(st: &mut State, index: usize) {
    st.current = Some(index);
    st.view = View::Viewer;
    st.pan = (0.0, 0.0);
    st.zoom = st.items.get(index).and_then(|it| it.size).map(|(w, h)| layout::initial_zoom(w, h)).unwrap_or(Zoom::Fit);
    st.search_focus = false;
    ensure_full(st);
}

fn paint_viewer(st: &mut State, dc: HDC, client: RECT) {
    ensure_full(st);
    let Some(i) = st.current else { return };
    let Some(it) = st.items.get(i) else { return };
    let (name, video, size, bytes, modified, duration) = (it.name.clone(), it.video, it.size, it.bytes, it.modified, it.duration);
    let path = it.path.clone();
    let tb = st.px(TOOLBAR_H);
    // A bottom bar holds the file name and the file actions, so the top bar stays short at any width.
    let bb = st.px(TOOLBAR_H);
    let body_bottom = client.bottom - bb;
    gdi::fill(dc, rect(0, 0, client.right, tb), gdi::BG_SIDEBAR);
    gdi::fill(dc, rect(0, tb - 1, client.right, tb), gdi::LINE);
    gdi::fill(dc, rect(0, body_bottom, client.right, client.bottom), gdi::BG_SIDEBAR);
    gdi::fill(dc, rect(0, body_bottom, client.right, body_bottom + 1), gdi::LINE);

    // Rail of thumbnails (collapsible).
    let rail_w = if st.rail { st.px(RAIL_W) } else { 0 };
    if rail_w > 0 {
        let area = rect(0, tb, rail_w, body_bottom);
        gdi::fill(dc, area, gdi::BG_PANEL);
        let cell = st.px(84);
        let pos = st.visible.iter().position(|&v| v == i).unwrap_or(0) as i32;
        let per_view = ((area.bottom - area.top) / cell).max(1);
        let first = (pos - per_view / 2).max(0) as usize;
        let mut y = area.top + st.px(8);
        for (p, &vi) in st.visible.iter().enumerate().skip(first) {
            if y > area.bottom {
                break;
            }
            let r = rect(st.px(12), y, rail_w - st.px(12), y + cell - st.px(10));
            let hit = Hit::RailItem(p);
            let fill = if vi == i { gdi::BG_ACTIVE } else if st.hover == Some(hit) { gdi::BG_HOVER } else { gdi::BG_SIDEBAR };
            gdi::rounded(dc, r, fill, fill, st.px(6));
            if let Some(th) = &st.items[vi].thumb {
                blit_fit(dc, th, rect(r.left + st.px(4), r.top + st.px(4), r.right - st.px(4), r.bottom - st.px(4)));
            }
            if vi == i {
                gdi::rounded_border(dc, r, gdi::ACCENT, st.px(2).max(2), st.px(6));
            }
            st.hits.push((r, hit));
            y += cell;
        }
    }

    // The image.
    let area = rect(rail_w, tb, client.right, body_bottom);
    gdi::fill(dc, area, gdi::BG_CANVAS);
    let inset = st.px(16);
    let view = rect(area.left + inset, area.top + inset, area.right - inset, area.bottom - inset);
    st.image_area = view;
    let (aw, ah) = ((view.right - view.left) as f64, (view.bottom - view.top) as f64);
    let mut zoom_label = String::new();
    st.minimap_rect = RECT::default();
    if let Some(full) = st.full.as_ref().filter(|f| f.path == path) {
        let (fw, fh) = (full.dib.width as f64, full.dib.height as f64);
        // Scales are in original pixels; the decoded copy may be smaller by `factor`.
        let (ow, oh) = (fw * full.factor, fh * full.factor);
        // Long captures get a minimap strip on the right; the image keeps clear of it.
        let mut aw = aw;
        let mut view = view;
        if !video && oh * layout::scale_for(st.zoom, ow, oh, aw, ah) > ah * 3.0 && full.minimap.is_some() {
            let reserve = st.px(64) + st.px(16);
            aw -= reserve as f64;
            view.right -= reserve;
            st.image_area = view;
        }
        let mut s = layout::scale_for(st.zoom, ow, oh, aw, ah);
        if video {
            s = layout::scale_for(Zoom::Fit, ow, oh, aw, ah - st.px(80) as f64);
        }
        let (dw, dh) = (ow * s, oh * s);
        st.shown = (dw, dh);
        st.pan.0 = layout::clamp_pan(st.pan.0, dw, aw);
        st.pan.1 = layout::clamp_pan(st.pan.1, dh, ah);
        let ox = view.left as f64 + if dw < aw { (aw - dw) / 2.0 } else { -st.pan.0 };
        let oy = view.top as f64 + if dh < ah { (ah - dh) / 2.0 } else { -st.pan.1 };
        // Only the visible part is stretched.
        let vis = rect(view.left.max(ox as i32), view.top.max(oy as i32), view.right.min((ox + dw) as i32), view.bottom.min((oy + dh) as i32));
        if vis.right > vis.left && vis.bottom > vis.top {
            let k = 1.0 / (s * full.factor);
            let src = rect(
                ((vis.left as f64 - ox) * k) as i32,
                ((vis.top as f64 - oy) * k) as i32,
                (((vis.right as f64 - ox) * k).ceil() as i32).min(full.dib.width),
                (((vis.bottom as f64 - oy) * k).ceil() as i32).min(full.dib.height),
            );
            blit(dc, &full.dib, vis, src);
        }
        st.hits.push((view, Hit::Image));
        zoom_label = format!("{}%", (s * 100.0).round());
        // Minimap for very long captures.
        if !video && dh > ah * 3.0 {
            if let Some(mm) = &full.minimap {
                let mw = st.px(64);
                let strip = rect(area.right - mw - st.px(8), view.top, area.right - st.px(8), view.bottom);
                gdi::rounded(dc, strip, gdi::BG_SIDEBAR, gdi::BG_SIDEBAR, st.px(6));
                let mr = fit(rect(strip.left + 4, strip.top + 4, strip.right - 4, strip.bottom - 4), mm.width, mm.height);
                blit(dc, mm, mr, rect(0, 0, mm.width, mm.height));
                let mh = (mr.bottom - mr.top) as f64;
                let vt = mr.top + (st.pan.1 / dh * mh) as i32;
                let vb = mr.top + ((st.pan.1 + ah) / dh * mh).min(mh) as i32;
                gdi::rounded_border(dc, rect(mr.left - 2, vt, mr.right + 2, vb.max(vt + 4)), gdi::ACCENT, 2, st.px(3));
                st.minimap_rect = mr;
                st.hits.push((strip, Hit::Minimap));
            }
        }
        if video {
            let by = view.bottom - st.px(56);
            let label = "Play";
            let bw = button_w(st, dc, label, Kind::Primary);
            button(st, dc, (view.left + view.right) / 2 - bw / 2, by, label, Hit::Act(Act::Open), Kind::Primary, false);
        }
    } else {
        gdi::text(dc, "Opening", view, gdi::TEXT_3, st.fonts.small, CENTER_LINE);
    }

    // Toolbar.
    let y = (tb - st.px(36)) / 2;
    let mut x = st.px(12);
    x += button(st, dc, x, y, "Back", Hit::Back, Kind::Ghost, false) + st.px(4);
    x += button(st, dc, x, y, if st.rail { "Hide thumbnails" } else { "Thumbnails" }, Hit::Rail, Kind::Ghost, false) + st.px(12);
    if !video {
        x += button(st, dc, x, y, "Edit", Hit::Act(Act::Edit), Kind::Primary, false) + st.px(4);
        x += button(st, dc, x, y, "Copy text", Hit::Act(Act::CopyText), Kind::Ghost, false) + st.px(4);
        x += button(st, dc, x, y, "Pin", Hit::Act(Act::Pin), Kind::Ghost, false) + st.px(12);
    }
    let mut meta: Vec<String> = Vec::new();
    if let Some((w, h)) = size {
        meta.push(format!("{w} x {h}"));
    }
    if let Some(d) = duration {
        meta.push(media::format_duration(d));
    }
    meta.push(format_bytes(bytes));
    meta.push(when(modified));
    // Bottom bar: name and details on the left, file actions on the right.
    let by = body_bottom + (bb - st.px(36)) / 2;
    let mut bright = client.right - st.px(12);
    bright -= button(st, dc, bright, by, "Delete", Hit::Act(Act::Delete), Kind::Ghost, true) + st.px(4);
    let fav = crate::settings().favorites.contains(&path.display().to_string());
    bright -= button(st, dc, bright, by, if fav { "Unfavorite" } else { "Favorite" }, Hit::Act(Act::Favorite), Kind::Ghost, true) + st.px(4);
    bright -= button(st, dc, bright, by, "Show in folder", Hit::Act(Act::Show), Kind::Ghost, true) + st.px(4);
    bright -= button(st, dc, bright, by, "Copy path", Hit::Act(Act::CopyPath), Kind::Ghost, true) + st.px(4);
    bright -= button(st, dc, bright, by, "Copy file", Hit::Act(Act::CopyFile), Kind::Ghost, true) + st.px(4);
    if !video && crate::editor::export_for(&path) != path {
        bright -= button(st, dc, bright, by, "Copy original", Hit::Act(Act::CopyOriginal), Kind::Ghost, true) + st.px(4);
    }
    bright -= st.px(8);
    let name_r = rect(st.px(20), body_bottom, bright, client.bottom);
    if name_r.right - name_r.left > st.px(80) {
        gdi::text(dc, &name, rect(name_r.left, body_bottom + st.px(8), name_r.right, body_bottom + bb / 2 + st.px(2)), gdi::TEXT, st.fonts.body_b, LEFT_LINE);
        gdi::text(dc, &meta.join("  \u{00B7}  "), rect(name_r.left, body_bottom + bb / 2 + st.px(2), name_r.right, client.bottom - st.px(8)), gdi::TEXT_3, st.fonts.mono, LEFT_LINE);
    }

    let mut right = client.right - st.px(12);
    let _ = x;
    if !video {
        let large = size.map(|(w, h)| share::smaller_size(w, h).is_some()).unwrap_or(false);
        if large {
            right -= button(st, dc, right, y, "Copy smaller image", Hit::Act(Act::CopySmaller), Kind::Ghost, true) + st.px(4);
        }
        right -= button(st, dc, right, y, "Copy image", Hit::Act(Act::CopyImage), Kind::Secondary, true) + st.px(16);
        // Zoom controls.
        right -= button(st, dc, right, y, "+", Hit::ZoomStep(true), Kind::Ghost, true) + st.px(2);
        let zw = st.px(52);
        gdi::text(dc, &zoom_label, rect(right - zw, y, right, y + st.px(36)), gdi::TEXT_2, st.fonts.mono, CENTER_LINE);
        right -= zw + st.px(2);
        right -= button(st, dc, right, y, "-", Hit::ZoomStep(false), Kind::Ghost, true) + st.px(8);
        for (z, label) in [(Zoom::Scale(1.0), "100%"), (Zoom::FitWidth, "Fit width"), (Zoom::Fit, "Fit")] {
            let on = st.zoom == z;
            let wch = gdi::measure(dc, label, if on { st.fonts.small_b } else { st.fonts.small }).0 + st.px(24);
            chip(st, dc, right - wch, y + st.px(3), label, Hit::ZoomTo(z), on);
            right -= wch + st.px(6);
        }
    }
    let _ = right;
}

// ---------------------------------------------------------------------------------------------------------------
// Settings.

fn snipping_print_screen_setting() -> Option<bool> {
    use windows::Win32::System::Registry::*;
    let mut value = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Control Panel\\Keyboard"), w!("PrintScreenKeyForSnippingEnabled"), RRF_RT_REG_DWORD, None, Some(&mut value as *mut _ as *mut _), Some(&mut size))
    };
    (r.0 == 0).then_some(value != 0)
}

fn paint_settings(st: &mut State, dc: HDC, main: RECT) {
    let pad = st.px(PAD);
    st.viewport = rect(main.left, st.px(96), main.right, main.bottom);
    let left = main.left + pad;
    let right = (main.right - pad).min(left + st.px(760));
    let s = crate::settings();
    let startup_on = startup::enabled();
    let top0 = st.viewport.top - st.scroll[1];
    let mut y = top0;
    let vt = st.viewport.top;

    let section = |st: &State, dc: HDC, y: &mut i32, title: &str| {
        *y += st.px(12);
        gdi::text(dc, title, rect(left, *y, right, *y + st.px(20)), gdi::TEXT_3, st.fonts.small_b, LEFT_LINE);
        *y += st.px(30);
    };
    let paragraph = |st: &State, dc: HDC, y: &mut i32, text: &str| {
        let mut r = rect(left, *y, right, *y + st.px(200));
        let calc = gdi::text(dc, text, r, gdi::TEXT_3, st.fonts.small, DRAW_TEXT_FORMAT(WRAP.0 | DT_CALCRECT.0));
        r.bottom = r.top + (calc.bottom - calc.top);
        gdi::text(dc, text, r, gdi::TEXT_3, st.fonts.small, WRAP);
        *y += (calc.bottom - calc.top) + st.px(10);
    };
    let toggle_row = |st: &mut State, dc: HDC, y: &mut i32, opt: Opt, label: &str, desc: &str, on: bool| {
        let row = rect(left - st.px(12), *y, right + st.px(12), *y + st.px(60));
        let hit = Hit::Toggle(opt);
        if st.hover == Some(hit) {
            gdi::rounded(dc, row, gdi::BG_SIDEBAR, gdi::BG_SIDEBAR, st.px(8));
        }
        gdi::text(dc, label, rect(left, row.top + st.px(10), right - st.px(60), row.top + st.px(32)), gdi::TEXT, st.fonts.body, LEFT_LINE);
        gdi::text(dc, desc, rect(left, row.top + st.px(32), right - st.px(60), row.top + st.px(50)), gdi::TEXT_3, st.fonts.small, LEFT_LINE);
        switch(st, dc, right, (row.top + row.bottom) / 2, on);
        focus_ring(st, dc, row, hit, st.px(8));
        if row.top >= vt - st.px(30) {
            st.hits.push((rect(row.left, row.top.max(vt), row.right, row.bottom), hit));
        }
        *y += st.px(64);
    };

    // Default capture.
    section(st, dc, &mut y, "Default capture");
    let w = button(st, dc, left, y, "Use KELVRA as my capture tool", Hit::Setup, Kind::Secondary, false);
    let _ = w;
    y += st.px(48);
    if st.setup_ran {
        let hook_ok = hook::installed();
        let win_setting = snipping_print_screen_setting();
        let region = keys::effective(&s.bindings)[Action::Region.index()].1;
        let tested = st.tested.contains(&Action::Region);
        let lines: Vec<(COLORREF, String)> = vec![
            if hook_ok { (gdi::STATUS_OK, "Active: KELVRA Capture receives shortcut keys.".into()) } else { (gdi::STATUS_ERROR, "Needs setup: shortcut keys could not be registered. Restart KELVRA Capture.".into()) },
            match (region, tested, st.testing == Some(Action::Region)) {
                (None, _, _) => (gdi::STATUS_IDLE, "Needs setup: Print Screen is not assigned. Reset it under Keyboard shortcuts.".into()),
                (Some(_), true, _) => (gdi::STATUS_OK, "Active: Print Screen opened KELVRA's region selector in the test.".into()),
                (Some(_), false, true) => (gdi::STATUS_BLOCKED, "Testing: press Print Screen now.".into()),
                (Some(_), false, false) => (gdi::STATUS_BLOCKED, "Not tested yet: choose Test next to Capture a region.".into()),
            },
            match win_setting {
                Some(true) => (gdi::STATUS_BLOCKED, "Conflicting: Windows' \"Use the Print Screen key to open screen capture\" is on. While KELVRA runs it takes the key first; turn the Windows setting off so Snipping Tool does not take Print Screen when KELVRA is closed. Snipping Tool stays available from Start and Win+Shift+S.".into()),
                Some(false) => (gdi::STATUS_OK, "Windows' Print Screen setting is off, so the key comes to KELVRA.".into()),
                None => (gdi::STATUS_IDLE, "Windows has no saved Print Screen setting. Check \"Use the Print Screen key to open screen capture\" in Windows keyboard settings.".into()),
            },
            if startup_on { (gdi::STATUS_OK, "Active: KELVRA Capture starts when you sign in.".into()) } else { (gdi::STATUS_IDLE, "Needs setup: Start Capture when I sign in is off.".into()) },
            (gdi::STATUS_OK, "Win+PrtScn is handled by KELVRA directly: a full-screen capture on the stack and in the Library.".into()),
        ];
        for (color, text) in lines {
            let d = st.px(8);
            gdi::rounded(dc, rect(left, y + st.px(6), left + d, y + st.px(6) + d), color, color, d);
            let mut r = rect(left + st.px(20), y, right, y + st.px(200));
            let calc = gdi::text(dc, &text, r, gdi::TEXT_2, st.fonts.small, DRAW_TEXT_FORMAT(WRAP.0 | DT_CALCRECT.0));
            r.bottom = r.top + (calc.bottom - calc.top);
            gdi::text(dc, &text, r, gdi::TEXT_2, st.fonts.small, WRAP);
            y += (calc.bottom - calc.top) + st.px(10);
        }
        button(st, dc, left, y, "Open Windows keyboard settings", Hit::KeyboardSettings, Kind::Secondary, false);
        y += st.px(52);
    } else {
        paragraph(st, dc, &mut y, "Checks that Print Screen opens KELVRA's region selector, that Win+PrtScn captures the full screen, and that Capture starts when you sign in. It shows what works and what needs a change in Windows.");
    }

    // Keyboard shortcuts.
    section(st, dc, &mut y, "Keyboard shortcuts");
    let bindings = keys::effective(&s.bindings);
    let hook_ok = hook::installed();
    for (idx, (action, combo)) in bindings.iter().enumerate() {
        let row = rect(left - st.px(12), y, right + st.px(12), y + st.px(56));
        if st.recording == Some(*action) || st.testing == Some(*action) {
            gdi::rounded(dc, row, gdi::BG_ELEVATED, gdi::ACCENT, st.px(8));
        }
        gdi::text(dc, action.label(), rect(left, row.top + st.px(6), left + st.px(260), row.top + st.px(30)), gdi::TEXT, st.fonts.body, LEFT_LINE);
        let (color, label) = if st.recording == Some(*action) {
            (gdi::ACCENT, "Press the new keys. Esc cancels.".to_string())
        } else if st.testing == Some(*action) {
            (gdi::ACCENT, "Press the keys now.".to_string())
        } else {
            match combo {
                None => (gdi::STATUS_IDLE, "Not assigned".to_string()),
                Some(c) if !hook_ok => (gdi::STATUS_ERROR, format!("{}  \u{00B7}  Not registered", c.display())),
                Some(c) if st.tested.contains(action) => (gdi::STATUS_OK, format!("{}  \u{00B7}  Works", c.display())),
                Some(c) if c.vk == keys::VK_SNAPSHOT && !c.ctrl && !c.alt && !c.shift && !c.win && snipping_print_screen_setting() == Some(true) => {
                    (gdi::STATUS_BLOCKED, format!("{}  \u{00B7}  Windows also uses this key", c.display()))
                }
                Some(c) => (gdi::STATUS_OK, format!("{}  \u{00B7}  Active", c.display())),
            }
        };
        status(st, dc, left, row.top + st.px(42), color, &label);
        let by = row.top + st.px(10);
        let mut bx = right;
        if row.top >= vt - st.px(20) {
            bx -= button(st, dc, bx, by, "Reset", Hit::KeyReset(idx), Kind::Ghost, true) + st.px(4);
            bx -= button(st, dc, bx, by, "Clear", Hit::KeyClear(idx), Kind::Ghost, true) + st.px(4);
            if combo.is_some() {
                bx -= button(st, dc, bx, by, "Test", Hit::KeyTest(idx), Kind::Ghost, true) + st.px(4);
            }
            button(st, dc, bx, by, "Change", Hit::KeyChange(idx), Kind::Secondary, true);
        }
        y += st.px(60);
    }
    paragraph(st, dc, &mut y, "Shortcuts work in any app while KELVRA Capture runs, including with KELVRA Bench closed. Win+V stays with Windows for clipboard history. A key held down starts one capture.");

    // After a capture.
    section(st, dc, &mut y, "After a capture");
    toggle_row(st, dc, &mut y, Opt::LeftEdge, "Show new captures on the left edge", "When off, they appear on the right edge of the screen.", !s.thumbnails_right);
    gdi::text(dc, "Hide captures from the screen edge after", rect(left, y + st.px(6), right, y + st.px(28)), gdi::TEXT, st.fonts.body, LEFT_LINE);
    let mut cx = left;
    let cy = y + st.px(36);
    for (secs, label) in HIDE_CHOICES {
        cx += chip(st, dc, cx, cy, label, Hit::Hide(secs), s.hide_after_seconds == secs) + st.px(8);
    }
    y += st.px(80);

    // Clipboard.
    section(st, dc, &mut y, "Clipboard");
    toggle_row(st, dc, &mut y, Opt::AutoCopy, "Auto-copy screenshots", "Copies each new screenshot as an image. It replaces what Ctrl+V pastes.", s.copy_after_capture);
    let history = share::clipboard_history_enabled();
    let (color, text) = match history {
        Some(true) => (gdi::STATUS_OK, "Clipboard history is on. Press Win+V to see your copied text and screenshots."),
        Some(false) => (gdi::STATUS_IDLE, "Clipboard history is off. Turn it on in Windows to keep earlier copies; then press Win+V."),
        None => (gdi::STATUS_IDLE, "Windows has not reported clipboard history yet. Turn it on in Windows, then press Win+V."),
    };
    status(st, dc, left, y + st.px(10), color, text);
    y += st.px(30);
    paragraph(st, dc, &mut y, "Windows keeps images under 4 MB in clipboard history. A larger screenshot is still copied for Ctrl+V and kept at full size on disk and in the Library; the Viewer offers Copy smaller image for history. Windows' own history and sync settings apply.");
    button(st, dc, left, y, "Open Windows clipboard settings", Hit::ClipboardSettings, Kind::Secondary, false);
    y += st.px(52);

    // Storage.
    section(st, dc, &mut y, "Storage");
    gdi::text(dc, "Screenshot save location", rect(left, y, right, y + st.px(22)), gdi::TEXT, st.fonts.body, LEFT_LINE);
    y += st.px(24);
    let custom = !s.folder.trim().is_empty();
    let kind = if custom { "Custom folder" } else { "Windows Screenshots folder (default)" };
    gdi::text(dc, kind, rect(left, y, right, y + st.px(18)), gdi::TEXT_3, st.fonts.small, LEFT_LINE);
    y += st.px(20);
    gdi::text(dc, &st.save_folder.display().to_string(), rect(left, y, right, y + st.px(18)), gdi::TEXT_2, st.fonts.mono, DRAW_TEXT_FORMAT(LEFT_LINE.0 | DT_PATH_ELLIPSIS.0));
    y += st.px(28);
    if y >= vt - st.px(30) {
        let mut bx = left;
        bx += button(st, dc, bx, y, "Choose folder", Hit::ChooseFolder, Kind::Secondary, false) + st.px(8);
        bx += button(st, dc, bx, y, "Open folder", Hit::OpenFolder, Kind::Secondary, false) + st.px(8);
        if custom {
            button(st, dc, bx, y, "Restore default", Hit::RestoreFolder, Kind::Ghost, false);
        }
    }
    y += st.px(48);
    paragraph(st, dc, &mut y, "New screenshots go here. Existing ones stay where they are and stay in the Library. If the folder becomes unavailable, KELVRA stops and asks; it never saves somewhere else on its own.");
    toggle_row(st, dc, &mut y, Opt::Import, "Import Windows screenshots into Capture", "Shows screenshots Windows saves itself on the stack and in the Library. The Windows file is kept as it is.", s.import_windows_screenshots);

    // Recording.
    section(st, dc, &mut y, "Recording");
    toggle_row(st, dc, &mut y, Opt::RecSys, "Record system sound", "What the PC plays: video calls, browser tabs, apps.", s.record_system_audio);
    toggle_row(st, dc, &mut y, Opt::RecMic, "Record the microphone", "Mixed with system sound into one track. Can be muted while recording.", s.record_mic);
    toggle_row(st, dc, &mut y, Opt::RecCursor, "Show the pointer", "Draws the mouse pointer into the video.", s.record_cursor);
    gdi::text(dc, "Frame rate", rect(left, y + st.px(6), right, y + st.px(28)), gdi::TEXT, st.fonts.body, LEFT_LINE);
    let mut cx = left;
    for (fps, label) in [(30u32, "30 fps"), (60, "60 fps")] {
        cx += chip(st, dc, cx, y + st.px(34), label, Hit::Fps(fps), s.record_fps == fps) + st.px(8);
    }
    y += st.px(78);
    paragraph(st, dc, &mut y, "Recordings are saved as MP4 in the screenshot save location. Open one in the Library to play it, trim it, save a frame or export a GIF.");

    // System.
    section(st, dc, &mut y, "System");
    toggle_row(st, dc, &mut y, Opt::Startup, "Start Capture when I sign in", if startup_on { "On: shortcuts are registered at sign-in." } else { "Off: shortcuts work only after you open KELVRA Capture." }, startup_on);
    let (c, t) = if hook::installed() { (gdi::STATUS_OK, "Shortcut registration succeeded in this session.") } else { (gdi::STATUS_ERROR, "Shortcut registration failed in this session.") };
    status(st, dc, left, y + st.px(10), c, t);
    y += st.px(34);
    let version = format!("KELVRA Capture {}", env!("CARGO_PKG_VERSION"));
    gdi::text(dc, &version, rect(left, y, right, y + st.px(18)), gdi::TEXT_3, st.fonts.mono, LEFT_LINE);
    y += st.px(18) + pad;

    st.content_h[1] = y - top0;
    clamp_scroll(st);
    gdi::fill(dc, rect(main.left, 0, main.right, st.px(96)), gdi::BG_CANVAS);
    if st.scroll[1] > 0 {
        gdi::fill(dc, rect(main.left, st.px(96) - 1, main.right, st.px(96)), gdi::LINE);
    }
    gdi::text(dc, "Settings", rect(left, st.px(22), right, st.px(52)), gdi::TEXT, st.fonts.title, LEFT_LINE);
    gdi::text(dc, "Changes apply right away, without a restart.", rect(left, st.px(52), right, st.px(72)), gdi::TEXT_3, st.fonts.small, LEFT_LINE);
    // Header hits must win over rows scrolled under the header.
    let (min_top, header_bottom) = (vt - st.px(48), st.px(96));
    st.hits.retain(|(r, _)| r.top >= min_top || r.bottom <= header_bottom);
    paint_scrollbar(st, dc, main);
}

fn paint_toast(st: &State, dc: HDC, area: RECT) {
    let Some((msg, _)) = &st.toast else { return };
    let max_w = (area.right - area.left - st.px(64)).min(st.px(720));
    let (tw, _) = gdi::measure(dc, msg, st.fonts.body);
    let w = (tw + st.px(40)).min(max_w);
    let h = st.px(40);
    let cx = (area.left + area.right) / 2;
    let r = rect(cx - w / 2, area.bottom - st.px(24) - h, cx + w / 2, area.bottom - st.px(24));
    gdi::rounded(dc, r, gdi::BG_ELEVATED, gdi::BORDER, st.px(8));
    gdi::text(dc, msg, rect(r.left + st.px(20), r.top, r.right - st.px(20), r.bottom), gdi::TEXT, st.fonts.body, LEFT_LINE);
}

fn paint_confirm(st: &mut State, dc: HDC, client: RECT) {
    let Some(paths) = st.confirm.clone() else { return };
    if let Some(dim) = Dib::new(1, 1) {
        unsafe {
            *dim.bits = 0x18;
            *dim.bits.add(1) = 0x19;
            *dim.bits.add(2) = 0x1A;
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 180, AlphaFormat: 0 };
            let _ = AlphaBlend(dc, 0, 0, client.right, client.bottom, dim.dc, 0, 0, 1, 1, blend);
        }
    }
    st.hits.push((client, Hit::Modal));
    let (w, h) = (st.px(460), st.px(200));
    let (cx, cy) = (client.right / 2, client.bottom / 2);
    let r = rect(cx - w / 2, cy - h / 2, cx + w / 2, cy + h / 2);
    gdi::rounded(dc, r, gdi::BG_ELEVATED, gdi::BORDER, st.px(12));
    let pad = st.px(24);
    let title = if paths.len() == 1 { "Delete this capture?".to_string() } else { format!("Delete {} captures?", paths.len()) };
    gdi::text(dc, &title, rect(r.left + pad, r.top + pad, r.right - pad, r.top + pad + st.px(24)), gdi::TEXT, st.fonts.body_b, LEFT_LINE);
    let body = if paths.len() == 1 {
        let name = paths[0].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        format!("{name} is removed from disk. This cannot be undone.")
    } else {
        format!("{} files are removed from disk. This cannot be undone.", paths.len())
    };
    gdi::text(dc, &body, rect(r.left + pad, r.top + pad + st.px(34), r.right - pad, r.bottom - st.px(70)), gdi::TEXT_2, st.fonts.body, DRAW_TEXT_FORMAT(WRAP.0 | DT_END_ELLIPSIS.0));
    let by = r.bottom - pad - st.px(36);
    let mut right = r.right - pad;
    right -= button(st, dc, right, by, "Delete", Hit::ConfirmDelete, Kind::Primary, true) + st.px(8);
    button(st, dc, right, by, "Cancel", Hit::ConfirmCancel, Kind::Secondary, true);
}

// ---------------------------------------------------------------------------------------------------------------
// Actions.

fn begin_capture(hwnd: HWND, action: Action) {
    with_state(|st| {
        st.hidden_for_capture = true;
        st.confirm = None;
        st.pending_action = Some(action);
    });
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        // Give the desktop a moment to repaint without this window before the screen is frozen.
        SetTimer(Some(hwnd), TIMER_SNIP, 220, None);
    }
}

fn copy_image(hwnd: HWND, path: &Path, smaller: bool) -> Result<String, String> {
    let (px, w, h, png) = share::read_bgra(path)?;
    match (smaller, share::smaller_size(w, h)) {
        (true, Some((sw, sh))) => {
            let img = image::RgbaImage::from_raw(w, h, px).ok_or("The capture could not be read.")?;
            let small = image::imageops::resize(&img, sw, sh, image::imageops::FilterType::Triangle).into_raw();
            share::copy_image(hwnd, &small, sw, sh, None)?;
            Ok(format!("Copied at {sw} x {sh}, small enough for clipboard history. The saved file is unchanged."))
        }
        _ => {
            share::copy_image(hwnd, &px, w, h, Some(&png))?;
            if share::smaller_size(w, h).is_some() {
                Ok("Copied. Paste with Ctrl+V. It is over 4 MB, so Windows may leave it out of Win+V history.".into())
            } else {
                Ok("Copied. Paste with Ctrl+V.".into())
            }
        }
    }
}

fn run_act(hwnd: HWND, act: Act) {
    let Some(paths) = with_state(|st| st.targets()) else { return };
    if paths.is_empty() {
        return toast("Select a capture first.");
    }
    let n = paths.len();
    // Copies and drags use the annotated export when there is one.
    let exports: Vec<PathBuf> = paths.iter().map(|p| crate::editor::export_for(p)).collect();
    let result: Result<Option<String>, String> = match act {
        Act::Open => {
            if media::is_video(&paths[0]) {
                crate::player::open(&paths[0]);
            } else {
                share::open(&exports[0]);
            }
            Ok(None)
        }
        Act::Edit => {
            crate::editor::open(&paths[0]);
            Ok(None)
        }
        Act::Pin => {
            crate::tools::pin(&exports[0]);
            Ok(None)
        }
        Act::Compare => {
            if paths.len() == 2 {
                crate::tools::compare(&exports[0], &exports[1]);
                Ok(None)
            } else {
                Err("Select two screenshots to compare.".into())
            }
        }
        Act::CopyText => {
            let path = exports[0].clone();
            if let Some(text) = crate::ocr::cached_text(&path).filter(|t| !t.trim().is_empty()) {
                share::copy_text(hwnd, &text).map(|_| Some("Text copied.".into()))
            } else {
                let target = hwnd.0 as isize;
                let _ = std::thread::Builder::new().name("kelvra-capture-copy-text".into()).spawn(move || {
                    let result = crate::ocr::recognize_file(&path).map(|lines| crate::ocr::text_of(&lines));
                    let boxed = Box::into_raw(Box::new(result));
                    unsafe {
                        if PostMessageW(Some(HWND(target as *mut _)), WM_APP_TEXT, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                            drop(Box::from_raw(boxed));
                        }
                    }
                });
                Ok(Some("Reading the text".into()))
            }
        }
        Act::CopyImage => copy_image(hwnd, &exports[0], false).map(Some),
        Act::CopyOriginal => copy_image(hwnd, &paths[0], false).map(|m| Some(format!("Original {}", m.to_lowercase()))),
        Act::CopySmaller => copy_image(hwnd, &exports[0], true).map(Some),
        Act::CopyFile => share::copy_files(&exports).map(|_| Some(if n == 1 { "File copied. Paste it into an upload box, chat or folder.".into() } else { format!("{n} files copied.") })),
        Act::CopyPath => {
            let text = paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\r\n");
            share::copy_text(hwnd, &text).map(|_| Some(if n == 1 { "Path copied.".into() } else { format!("{n} paths copied.") }))
        }
        Act::Show => share::show_in_folder(&paths[0]).map(|_| None),
        Act::Favorite => {
            let keys: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            let all_fav = keys.iter().all(|k| crate::settings().favorites.contains(k));
            crate::update_settings(|s| {
                if all_fav {
                    s.favorites.retain(|f| !keys.contains(f));
                } else {
                    for k in &keys {
                        if !s.favorites.contains(k) {
                            s.favorites.push(k.clone());
                        }
                    }
                }
            });
            with_state(rebuild_visible);
            Ok(Some(if all_fav { "Removed from favorites.".into() } else { "Added to favorites.".into() }))
        }
        Act::Delete => {
            with_state(|st| {
                st.confirm = Some(paths.clone());
                st.focus = Some(Hit::ConfirmCancel);
            });
            redraw_window();
            Ok(None)
        }
    };
    match result {
        Ok(Some(msg)) => toast(msg),
        Ok(None) => {}
        Err(e) => toast(e),
    }
}

fn delete_confirmed() {
    let Some(paths) = with_state(|st| {
        st.focus = None;
        st.confirm.take()
    })
    .flatten() else {
        return;
    };
    let mut failed = Vec::new();
    for p in &paths {
        if let Err(e) = std::fs::remove_file(p) {
            failed.push(format!("{}: {e}", p.display()));
            continue;
        }
        // The edits and the annotated export go with the capture.
        let _ = std::fs::remove_file(crate::editor::annotated_path(p));
        let _ = std::fs::remove_file(crate::editor::project_path(p));
        crate::ocr::forget(p);
    }
    with_state(|st| {
        for p in &paths {
            st.selected.remove(p);
        }
        if st.full.as_ref().map(|f| paths.contains(&f.path)).unwrap_or(false) {
            st.full = None;
            st.full_req = None;
        }
    });
    let fav: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    if crate::settings().favorites.iter().any(|f| fav.contains(f)) {
        crate::update_settings(|s| s.favorites.retain(|f| !fav.contains(f)));
    }
    // Move the Viewer to the next capture, or back to the Library.
    let next = with_state(|st| {
        let pos = st.current.and_then(|c| st.visible.iter().position(|&v| v == c));
        pos.map(|p| (st.view, p))
    })
    .flatten();
    rescan(false);
    if let Some((View::Viewer, p)) = next {
        with_state(|st| {
            if st.visible.is_empty() {
                st.view = View::Library;
                st.current = None;
            } else {
                let i = st.visible[p.min(st.visible.len() - 1)];
                open_viewer(st, i);
            }
        });
    }
    if failed.is_empty() {
        toast(if paths.len() == 1 { "Capture deleted.".to_string() } else { format!("{} captures deleted.", paths.len()) });
    } else {
        toast(format!("Not deleted: {}", failed.join("; ")));
    }
}

/// Saves the capture that failed, again to the current folder.
fn retry_save() {
    let Some(snip) = PENDING.with(|p| p.borrow_mut().take()) else {
        // Nothing waiting: re-check the folder.
        let dir = crate::folder(&crate::settings());
        match save::check_writable(&dir) {
            Ok(()) => {
                crate::set_save_error(None);
                toast(format!("{} is available again.", dir.display()));
            }
            Err(e) => {
                crate::set_save_error(Some(e.clone()));
                toast(e);
            }
        }
        return;
    };
    crate::set_save_error(None);
    crate::snip_done(Some(snip), crate::Source::Capture);
    if crate::save_error().is_none() {
        toast("Saved.");
    }
}

fn set_folder(new: Option<PathBuf>) {
    let old = crate::folder(&crate::settings());
    if let Some(dir) = &new {
        if let Err(e) = save::check_writable(dir) {
            return toast(format!("The folder was not changed. {e}"));
        }
    }
    crate::update_settings(|s| {
        let old_s = old.display().to_string();
        if !s.library_folders.contains(&old_s) {
            s.library_folders.push(old_s);
        }
        s.folder = new.as_ref().map(|d| d.display().to_string()).unwrap_or_default();
    });
    crate::set_save_error(None);
    let now = crate::folder(&crate::settings());
    toast(format!("New screenshots save to {}.", now.display()));
}

fn activate(hwnd: HWND, hit: Hit) {
    match hit {
        Hit::Nav(view) => {
            with_state(|st| {
                st.view = view;
                st.hover = None;
                st.search_focus = false;
            });
            if view == View::Library {
                rescan(false);
            }
        }
        // The picker and ruler close when they lose focus, so the window stays where it is for them.
        Hit::Capture(a @ (Action::ColorPicker | Action::Ruler)) => crate::run_action(HWND(crate::HOST.load(Ordering::Relaxed) as *mut _), a),
        // Stopping a recording needs no new capture.
        Hit::Capture(Action::Record) if crate::record::is_recording() => crate::record::stop(),
        Hit::Capture(a) => begin_capture(hwnd, a),
        Hit::OpenFolder => {
            if let Some(dir) = with_state(|st| st.save_folder.clone()) {
                let _ = std::fs::create_dir_all(&dir);
                share::open(&dir);
            }
        }
        Hit::Refresh => {
            rescan(false);
            toast("Library refreshed.");
        }
        Hit::Filter(f) => {
            with_state(|st| {
                st.filter = f;
                st.scroll[0] = 0;
                rebuild_visible(st);
            });
        }
        Hit::ListMode(on) => {
            with_state(|st| {
                st.list_mode = on;
                st.scroll[0] = 0;
            });
            crate::update_settings(|s| s.library_view = if on { "list".into() } else { "grid".into() });
        }
        Hit::Search => {
            with_state(|st| st.search_focus = true);
        }
        Hit::Tile(pos) => {
            with_state(|st| {
                if let Some(&i) = st.visible.get(pos) {
                    open_viewer(st, i);
                }
            });
        }
        Hit::RailItem(pos) => {
            with_state(|st| {
                if let Some(&i) = st.visible.get(pos) {
                    open_viewer(st, i);
                }
            });
        }
        Hit::Act(a) => run_act(hwnd, a),
        Hit::ClearSelection => {
            with_state(|st| st.selected.clear());
        }
        Hit::Back => back(),
        Hit::ZoomTo(z) => {
            with_state(|st| {
                st.zoom = z;
                st.pan = (0.0, 0.0);
            });
        }
        Hit::ZoomStep(up) => zoom_by(up, None),
        Hit::Rail => {
            with_state(|st| st.rail = !st.rail);
        }
        Hit::Toggle(opt) => match opt {
            Opt::AutoCopy => crate::update_settings(|s| s.copy_after_capture = !s.copy_after_capture),
            Opt::LeftEdge => crate::update_settings(|s| s.thumbnails_right = !s.thumbnails_right),
            Opt::Import => crate::update_settings(|s| s.import_windows_screenshots = !s.import_windows_screenshots),
            Opt::RecMic => crate::update_settings(|s| s.record_mic = !s.record_mic),
            Opt::RecSys => crate::update_settings(|s| s.record_system_audio = !s.record_system_audio),
            Opt::RecCursor => crate::update_settings(|s| s.record_cursor = !s.record_cursor),
            Opt::Startup => {
                if let Err(e) = startup::set(!startup::enabled()) {
                    toast(e);
                }
            }
        },
        Hit::Hide(secs) => crate::update_settings(|s| s.hide_after_seconds = secs),
        Hit::Fps(fps) => crate::update_settings(|s| s.record_fps = fps),
        Hit::ChooseFolder => {
            let start = crate::folder(&crate::settings());
            if let Some(dir) = save::pick_folder(hwnd, &start) {
                set_folder(Some(dir));
            }
        }
        Hit::RestoreFolder => set_folder(None),
        Hit::RetrySave => retry_save(),
        Hit::SaveToDefault => {
            set_folder(None);
            retry_save();
        }
        Hit::ClipboardSettings => share::open_settings("ms-settings:clipboard"),
        Hit::KeyboardSettings => share::open_settings("ms-settings:easeofaccess-keyboard"),
        Hit::Setup => {
            if !startup::enabled() {
                if let Err(e) = startup::set(true) {
                    toast(e);
                }
            }
            with_state(|st| {
                st.setup_ran = true;
                st.testing = Some(Action::Region);
            });
            hook::start_test(Action::Region);
            toast("Press Print Screen now to test it.");
        }
        Hit::KeyChange(i) => {
            with_state(|st| {
                st.recording = Some(keys::ACTIONS[i]);
                st.testing = None;
            });
            hook::start_recording();
        }
        Hit::KeyTest(i) => {
            with_state(|st| {
                st.testing = Some(keys::ACTIONS[i]);
                st.recording = None;
            });
            hook::start_test(keys::ACTIONS[i]);
        }
        Hit::KeyClear(i) => {
            let a = keys::ACTIONS[i];
            crate::update_settings(|s| {
                s.bindings.insert(a.id().to_string(), String::new());
            });
            toast(format!("{} has no shortcut now.", a.label()));
        }
        Hit::KeyReset(i) => {
            let a = keys::ACTIONS[i];
            match a.default_combo() {
                Some(c) => {
                    if let Some(other) = keys::taken_by(&crate::settings().bindings, &c, a) {
                        toast(format!("{} is used for \"{}\". Clear it there first.", c.display(), other.label()));
                    } else {
                        crate::update_settings(|s| {
                            s.bindings.remove(a.id());
                        });
                        toast(format!("{} is back to {}.", a.label(), c.display()));
                    }
                }
                None => {
                    crate::update_settings(|s| {
                        s.bindings.remove(a.id());
                    });
                    toast(format!("{} has no default shortcut.", a.label()));
                }
            }
        }
        Hit::ConfirmDelete => delete_confirmed(),
        Hit::ConfirmCancel => {
            with_state(|st| {
                st.confirm = None;
                st.focus = None;
            });
        }
        Hit::Image | Hit::Minimap | Hit::Scroll | Hit::Modal => {}
    }
    redraw_window();
}

fn back() {
    with_state(|st| {
        st.view = View::Library;
        st.full = None;
        st.full_req = None;
        // Keep the capture in view in the Library.
        if let Some(pos) = st.current.and_then(|c| st.visible.iter().position(|&v| v == c)) {
            if let Some(t) = st.tiles.get(pos) {
                let view_h = st.viewport.bottom - st.viewport.top;
                if t.top < st.scroll[0] || t.bottom > st.scroll[0] + view_h {
                    st.scroll[0] = (t.top - st.px(16)).max(0);
                }
            }
        }
    });
}

fn step_viewer(next: bool) {
    with_state(|st| {
        let Some(c) = st.current else { return };
        let Some(pos) = st.visible.iter().position(|&v| v == c) else { return };
        let np = if next { pos + 1 } else { pos.wrapping_sub(1) };
        if let Some(&i) = st.visible.get(np) {
            open_viewer(st, i);
        }
    });
}

/// Zooms one step, keeping the point under `at` (window pixels) still when given.
fn zoom_by(up: bool, at: Option<POINT>) {
    with_state(|st| {
        let (aw, ah) = ((st.image_area.right - st.image_area.left) as f64, (st.image_area.bottom - st.image_area.top) as f64);
        let Some(full) = st.full.as_ref() else { return };
        let (ow, oh) = (full.dib.width as f64 * full.factor, full.dib.height as f64 * full.factor);
        let s = layout::scale_for(st.zoom, ow, oh, aw, ah);
        let ns = layout::zoom_step(s, up);
        let p = at.unwrap_or(POINT { x: (st.image_area.left + st.image_area.right) / 2, y: (st.image_area.top + st.image_area.bottom) / 2 });
        let (vx, vy) = ((p.x - st.image_area.left) as f64, (p.y - st.image_area.top) as f64);
        let (ix, iy) = ((st.pan.0 + vx) / s, (st.pan.1 + vy) / s);
        st.zoom = Zoom::Scale(ns);
        st.pan = (ix * ns - vx, iy * ns - vy);
    });
    redraw_window();
}

fn hit_at(st: &State, p: POINT) -> Option<Hit> {
    st.hits.iter().rev().find(|(r, _)| inside(r, p)).map(|(_, h)| *h)
}

fn point(lp: LPARAM) -> POINT {
    POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 }
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

fn cycle_focus(back: bool) {
    with_state(|st| {
        let modal = st.confirm.is_some();
        let mut list: Vec<Hit> = Vec::new();
        for (_, h) in &st.hits {
            if h.focusable() && (!modal || matches!(h, Hit::ConfirmDelete | Hit::ConfirmCancel)) && !list.contains(h) {
                list.push(*h);
            }
        }
        if list.is_empty() {
            return;
        }
        let pos = st.focus.and_then(|f| list.iter().position(|h| *h == f));
        let next = match (pos, back) {
            (None, false) => 0,
            (None, true) => list.len() - 1,
            (Some(i), false) => (i + 1) % list.len(),
            (Some(i), true) => (i + list.len() - 1) % list.len(),
        };
        st.focus = Some(list[next]);
        st.search_focus = false;
    });
    redraw_window();
}

/// Moves the Library cursor. `shift` extends the selection.
fn move_cursor(to: Option<usize>, shift: bool) {
    with_state(|st| {
        let Some(pos) = to else { return };
        let Some(&i) = st.visible.get(pos) else { return };
        st.current = Some(i);
        if shift {
            let from = st.anchor.unwrap_or(pos);
            let (lo, hi) = (from.min(pos), from.max(pos));
            st.selected = st.visible[lo..=hi].iter().map(|&j| st.items[j].path.clone()).collect();
        } else {
            st.anchor = Some(pos);
        }
        // Keep it on screen.
        if let Some(t) = st.tiles.get(pos) {
            let view_h = st.viewport.bottom - st.viewport.top;
            let bottom = t.bottom + if st.list_mode { 0 } else { st.px(CAPTION) };
            if t.top < st.scroll[0] {
                st.scroll[0] = (t.top - st.px(8)).max(0);
            } else if bottom + st.px(16) > st.scroll[0] + view_h {
                st.scroll[0] = bottom + st.px(16) - view_h;
            }
        }
    });
    redraw_window();
}

fn key(hwnd: HWND, vk: VIRTUAL_KEY) {
    let ctrl = key_down(VK_CONTROL);
    let shift = key_down(VK_SHIFT);
    let Some((modal, focus, view, search, pos, count)) = with_state(|st| {
        let pos = st.current.and_then(|c| st.visible.iter().position(|&v| v == c));
        (st.confirm.is_some(), st.focus, st.view, st.search_focus, pos, st.visible.len())
    }) else {
        return;
    };
    if vk == VK_TAB {
        return cycle_focus(shift);
    }
    if modal {
        match vk {
            VK_ESCAPE => activate(hwnd, Hit::ConfirmCancel),
            VK_RETURN | VK_SPACE => activate(hwnd, focus.unwrap_or(Hit::ConfirmCancel)),
            VK_LEFT | VK_RIGHT => cycle_focus(vk == VK_LEFT),
            _ => {}
        }
        return;
    }
    if search {
        match vk {
            VK_ESCAPE => {
                with_state(|st| {
                    if st.query.is_empty() {
                        st.search_focus = false;
                    } else {
                        st.query.clear();
                        rebuild_visible(st);
                    }
                });
                redraw_window();
            }
            VK_RETURN | VK_DOWN => {
                with_state(|st| st.search_focus = false);
                move_cursor(Some(0), false);
            }
            VK_BACK => {
                with_state(|st| {
                    st.query.pop();
                    rebuild_visible(st);
                });
                redraw_window();
            }
            _ => {}
        }
        return;
    }
    if (vk == VK_RETURN || vk == VK_SPACE) && focus.is_some() {
        return activate(hwnd, focus.unwrap());
    }
    if ctrl && vk.0 == b'N' as u16 {
        return begin_capture(hwnd, Action::Region);
    }
    if ctrl && vk.0 == b'F' as u16 {
        with_state(|st| {
            st.view = View::Library;
            st.search_focus = true;
        });
        return redraw_window();
    }
    if vk == VK_F5 {
        return activate(hwnd, Hit::Refresh);
    }
    match view {
        View::Viewer => {
            match vk {
                VK_ESCAPE | VK_BACK => back(),
                VK_LEFT => step_viewer(false),
                VK_RIGHT => step_viewer(true),
                VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT | VK_HOME | VK_END => {
                    with_state(|st| {
                        let page = (st.image_area.bottom - st.image_area.top) as f64 * 0.9;
                        st.pan.1 = match vk {
                            VK_UP => st.pan.1 - st.px(80) as f64,
                            VK_DOWN => st.pan.1 + st.px(80) as f64,
                            VK_PRIOR => st.pan.1 - page,
                            VK_NEXT => st.pan.1 + page,
                            VK_HOME => 0.0,
                            _ => f64::MAX / 4.0,
                        };
                    });
                }
                VK_OEM_PLUS | VK_ADD => zoom_by(true, None),
                VK_OEM_MINUS | VK_SUBTRACT => zoom_by(false, None),
                _ if vk.0 == b'0' as u16 => activate(hwnd, Hit::ZoomTo(Zoom::Fit)),
                _ if vk.0 == b'1' as u16 => activate(hwnd, Hit::ZoomTo(Zoom::Scale(1.0))),
                _ if vk.0 == b'W' as u16 => activate(hwnd, Hit::ZoomTo(Zoom::FitWidth)),
                VK_DELETE => run_act(hwnd, Act::Delete),
                _ if ctrl && vk.0 == b'C' as u16 => run_act(hwnd, if shift { Act::CopyFile } else { Act::CopyImage }),
                _ => {}
            }
            redraw_window();
        }
        View::Library => {
            let rects = with_state(|st| st.tiles.clone()).unwrap_or_default();
            let target = match vk {
                VK_LEFT => Some(pos.map(|p| p.saturating_sub(1)).unwrap_or(0)),
                VK_RIGHT => Some(pos.map(|p| (p + 1).min(count.saturating_sub(1))).unwrap_or(0)),
                VK_UP | VK_DOWN => Some(match pos {
                    None => 0,
                    Some(p) => {
                        let list = with_state(|st| st.list_mode).unwrap_or(false);
                        if list {
                            if vk == VK_UP { p.saturating_sub(1) } else { (p + 1).min(count.saturating_sub(1)) }
                        } else {
                            layout::neighbor(&rects, p, vk == VK_DOWN).unwrap_or(p)
                        }
                    }
                }),
                VK_HOME => Some(0),
                VK_END => Some(count.saturating_sub(1)),
                _ => None,
            };
            if let Some(t) = target {
                if count > 0 {
                    with_state(|st| st.focus = None);
                    return move_cursor(Some(t), shift);
                }
                return;
            }
            match vk {
                VK_ESCAPE => {
                    with_state(|st| {
                        if st.focus.is_some() {
                            st.focus = None;
                        } else {
                            st.selected.clear();
                        }
                    });
                    redraw_window();
                }
                VK_SPACE => {
                    with_state(|st| {
                        if let Some(it) = st.current_item() {
                            let p = it.path.clone();
                            if !st.selected.remove(&p) {
                                st.selected.insert(p);
                            }
                        }
                    });
                    redraw_window();
                }
                VK_RETURN => {
                    with_state(|st| {
                        if let Some(c) = st.current {
                            open_viewer(st, c);
                        }
                    });
                    redraw_window();
                }
                VK_DELETE => run_act(hwnd, Act::Delete),
                _ if ctrl && vk.0 == b'A' as u16 => {
                    with_state(|st| st.selected = st.visible.iter().map(|&i| st.items[i].path.clone()).collect());
                    redraw_window();
                }
                _ if ctrl && vk.0 == b'C' as u16 => run_act(hwnd, if shift { Act::CopyFile } else { Act::CopyImage }),
                _ => {}
            }
        }
        View::Settings => {
            if vk == VK_ESCAPE {
                with_state(|st| st.focus = None);
                redraw_window();
            }
        }
    }
}

fn scroll_by(delta: i32) {
    with_state(|st| {
        if st.view == View::Viewer {
            st.pan.1 += delta as f64;
        } else {
            let vi = st.scroll_index();
            st.scroll[vi] += delta;
            clamp_scroll(st);
        }
    });
    redraw_window();
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    paint(st, dc);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_APP_THUMB => {
            let d = Box::from_raw(lp.0 as *mut Decoded);
            if d.gen == THUMB_GEN.load(Ordering::SeqCst) {
                with_state(|st| {
                    if let Some(it) = st.items.iter_mut().find(|it| it.path == d.path) {
                        it.duration = d.duration.or(it.duration);
                        if d.bgra.is_empty() {
                            it.failed = true;
                        } else {
                            it.thumb = Dib::from_bgra(&d.bgra, d.width as i32, d.height as i32);
                            if it.size.is_none() && d.full.0 > 0 {
                                it.size = Some(d.full);
                            }
                        }
                    }
                });
                redraw_window();
            }
            return LRESULT(0);
        }
        WM_APP_TEXT => {
            let result = Box::from_raw(lp.0 as *mut Result<String, String>);
            match *result {
                Ok(text) if text.trim().is_empty() => toast("No text was found in this capture."),
                Ok(text) => match share::copy_text(hwnd, &text) {
                    Ok(()) => toast(format!("Text copied: {} lines.", text.lines().count())),
                    Err(e) => toast(e),
                },
                Err(e) => toast(e),
            }
            return LRESULT(0);
        }
        WM_APP_FULL => {
            let d = Box::from_raw(lp.0 as *mut Decoded);
            if d.gen == FULL_GEN.load(Ordering::SeqCst) {
                with_state(|st| {
                    if let Some(dib) = Dib::from_bgra(&d.bgra, d.width as i32, d.height as i32) {
                        let factor = d.full.0 as f64 / d.width.max(1) as f64;
                        // A small copy for the minimap of long captures, made once.
                        let minimap = (d.height > d.width * 3).then(|| {
                            let (mw, mh) = media::fit_size(d.width, d.height, 120, 2000);
                            let mm = Dib::new(mw as i32, mh as i32)?;
                            blit(mm.dc, &dib, rect(0, 0, mw as i32, mh as i32), rect(0, 0, dib.width, dib.height));
                            Some(mm)
                        });
                        st.full = Some(Full { path: d.path.clone(), dib, factor, minimap: minimap.flatten() });
                        st.full_req = None;
                        if let Some(it) = st.items.iter_mut().find(|it| it.path == d.path) {
                            if it.size.is_none() {
                                it.size = Some(d.full);
                            }
                            if let Some((w, h)) = it.size {
                                if st.zoom == Zoom::Fit && st.pan == (0.0, 0.0) {
                                    st.zoom = layout::initial_zoom(w, h);
                                }
                            }
                        }
                    }
                });
                redraw_window();
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let p = point(lp);
            let drag = with_state(|st| {
                if !st.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    st.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                if let Some((y0, s0)) = st.scroll_drag {
                    let vi = st.scroll_index();
                    let travel = (st.track.bottom - st.track.top) - (st.thumb_rect.bottom - st.thumb_rect.top);
                    let max = st.content_h[vi] - (st.viewport.bottom - st.viewport.top);
                    if travel > 0 {
                        st.scroll[vi] = s0 + ((p.y - y0) as i64 * max as i64 / travel as i64) as i32;
                        clamp_scroll(st);
                    }
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return None;
                }
                if let Some((origin, (px0, py0))) = st.pan_drag {
                    st.pan = (px0 - (p.x - origin.x) as f64, py0 - (p.y - origin.y) as f64);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return None;
                }
                let hover = if st.confirm.is_some() { hit_at(st, p).filter(|h| matches!(h, Hit::ConfirmDelete | Hit::ConfirmCancel)) } else { hit_at(st, p) };
                if hover != st.hover {
                    st.hover = hover;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                let (hit, origin) = st.press?;
                let (dx, dy) = (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG));
                if (p.x - origin.x).abs() <= dx && (p.y - origin.y).abs() <= dy {
                    return None;
                }
                let paths = match hit {
                    Hit::Tile(pos) => {
                        let i = *st.visible.get(pos)?;
                        let path = st.items[i].path.clone();
                        if st.selected.contains(&path) {
                            st.targets()
                        } else {
                            vec![path]
                        }
                    }
                    Hit::Image => {
                        // A drag on the image pans when it is larger than the view; otherwise it drags the file.
                        let (aw, ah) = ((st.image_area.right - st.image_area.left) as f64, (st.image_area.bottom - st.image_area.top) as f64);
                        if st.shown.0 > aw + 1.0 || st.shown.1 > ah + 1.0 {
                            st.pan_drag = Some((origin, st.pan));
                            st.press = None;
                            return None;
                        }
                        st.current_item().map(|it| vec![it.path.clone()])?
                    }
                    _ => return None,
                };
                st.press = None;
                Some(paths)
            })
            .flatten();
            if let Some(paths) = drag {
                let _ = ReleaseCapture();
                let paths: Vec<PathBuf> = paths.iter().map(|p| crate::editor::export_for(p)).collect();
                if let Err(e) = share::drag(hwnd, &paths) {
                    toast(e);
                }
            }
            return LRESULT(0);
        }
        0x02A3 => {
            // WM_MOUSELEAVE
            with_state(|st| {
                st.tracking = false;
                st.hover = None;
            });
            redraw_window();
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let p = point(lp);
            let _ = SetFocus(Some(hwnd));
            let ctrl = key_down(VK_CONTROL);
            let shift = key_down(VK_SHIFT);
            let hit = with_state(|st| {
                let hit = hit_at(st, p);
                if hit == Some(Hit::Scroll) {
                    st.scroll_drag = Some((p.y, st.scroll[st.scroll_index()]));
                }
                if hit == Some(Hit::Minimap) && st.minimap_rect.bottom > st.minimap_rect.top {
                    let mh = (st.minimap_rect.bottom - st.minimap_rect.top) as f64;
                    let frac = ((p.y - st.minimap_rect.top) as f64 / mh).clamp(0.0, 1.0);
                    let ah = (st.image_area.bottom - st.image_area.top) as f64;
                    st.pan.1 = frac * st.shown.1 - ah / 2.0;
                }
                st.press = hit.map(|h| (h, p));
                st.search_focus = hit == Some(Hit::Search);
                if !matches!(hit, Some(h) if h.focusable()) {
                    st.focus = None;
                }
                // Ctrl+click and Shift+click select instead of opening.
                if let Some(Hit::Tile(pos)) = hit {
                    if ctrl || shift {
                        if let Some(&i) = st.visible.get(pos) {
                            let path = st.items[i].path.clone();
                            if shift {
                                let from = st.anchor.unwrap_or(pos);
                                let (lo, hi) = (from.min(pos), from.max(pos));
                                for &j in &st.visible[lo..=hi] {
                                    st.selected.insert(st.items[j].path.clone());
                                }
                            } else if !st.selected.remove(&path) {
                                st.selected.insert(path);
                            }
                            st.anchor = Some(pos);
                            st.current = Some(i);
                        }
                        st.press = None;
                    }
                }
                hit
            })
            .flatten();
            let _ = hit;
            let _ = SetCapture(hwnd);
            redraw_window();
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let p = point(lp);
            let fire = with_state(|st| {
                st.scroll_drag = None;
                st.pan_drag = None;
                let (pressed, _) = st.press.take()?;
                let now = hit_at(st, p)?;
                (now == pressed && !matches!(now, Hit::Image | Hit::Scroll | Hit::Modal | Hit::Minimap)).then_some(now)
            })
            .flatten();
            if let Some(hit) = fire {
                activate(hwnd, hit);
            }
            redraw_window();
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let p = point(lp);
            if with_state(|st| hit_at(st, p)).flatten() == Some(Hit::Image) {
                activate(hwnd, Hit::ZoomTo(Zoom::Scale(1.0)));
            }
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            if key_down(VK_CONTROL) && with_state(|st| st.view == View::Viewer).unwrap_or(false) {
                let mut p = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut p);
                zoom_by(delta > 0, Some(p));
                return LRESULT(0);
            }
            let step = with_state(|st| st.px(120)).unwrap_or(120);
            scroll_by(-delta * step / 120);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                let cursor = with_state(|st| match st.hover {
                    Some(Hit::Image) => {
                        let (aw, ah) = ((st.image_area.right - st.image_area.left) as f64, (st.image_area.bottom - st.image_area.top) as f64);
                        if st.shown.0 > aw + 1.0 || st.shown.1 > ah + 1.0 { IDC_SIZEALL } else { IDC_ARROW }
                    }
                    Some(Hit::Search) => IDC_IBEAM,
                    Some(Hit::Modal) | None => IDC_ARROW,
                    Some(_) => IDC_HAND,
                })
                .unwrap_or(IDC_ARROW);
                SetCursor(Some(LoadCursorW(None, cursor).unwrap_or_default()));
                return LRESULT(1);
            }
        }
        WM_CHAR => {
            let c = char::from_u32(wp.0 as u32);
            let typed = with_state(|st| {
                if !st.search_focus {
                    return false;
                }
                if let Some(ch) = c.filter(|ch| !ch.is_control()) {
                    st.query.push(ch);
                    st.scroll[0] = 0;
                    rebuild_visible(st);
                }
                true
            })
            .unwrap_or(false);
            if typed {
                redraw_window();
                return LRESULT(0);
            }
        }
        WM_KEYDOWN => {
            key(hwnd, VIRTUAL_KEY(wp.0 as u16));
            return LRESULT(0);
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_SNIP => {
                    let _ = KillTimer(Some(hwnd), TIMER_SNIP);
                    let host = HWND(crate::HOST.load(Ordering::Relaxed) as *mut _);
                    let action = with_state(|st| st.pending_action.take()).flatten().unwrap_or(Action::Region);
                    crate::run_action(host, action);
                    // Region captures finish later; the others are done now.
                    // Region, freeform and recording bring the window back themselves when they end.
                    if !crate::overlay::is_open() && !matches!(action, Action::Delayed | Action::Record | Action::Freeform) {
                        capture_finished();
                    }
                }
                TIMER_TOAST => {
                    let _ = KillTimer(Some(hwnd), TIMER_TOAST);
                    with_state(|st| st.toast = None);
                    redraw_window();
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            if (wp.0 & 0xFFFF) as u32 != WA_INACTIVE {
                rescan(false);
            }
        }
        WM_ENTERSIZEMOVE => {
            with_state(|st| st.sizing = true);
        }
        WM_EXITSIZEMOVE => {
            with_state(|st| st.sizing = false);
            redraw_window();
        }
        WM_SIZE => {
            redraw_window();
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            let scale = with_state(|st| st.scale).unwrap_or(1.0);
            info.ptMinTrackSize = POINT { x: (760.0 * scale) as i32, y: (560.0 * scale) as i32 };
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let dpi = (wp.0 & 0xFFFF) as f64;
            let suggested = &*(lp.0 as *const RECT);
            with_state(|st| {
                st.scale = dpi / 96.0;
                st.fonts = Fonts::new(st.scale);
                st.icon = crate::load_icon((24.0 * st.scale).round() as i32);
            });
            let _ = SetWindowPos(hwnd, None, suggested.left, suggested.top, suggested.right - suggested.left, suggested.bottom - suggested.top, SWP_NOZORDER | SWP_NOACTIVATE);
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            THUMB_GEN.fetch_add(1, Ordering::SeqCst);
            FULL_GEN.fetch_add(1, Ordering::SeqCst);
            hook::cancel_mode();
            let _ = KillTimer(Some(hwnd), TIMER_TOAST);
            let _ = KillTimer(Some(hwnd), TIMER_SNIP);
            STATE.with(|s| s.borrow_mut().take());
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
    fn sizes_read_like_file_explorer() {
        assert_eq!(format_bytes(900), "900 B");
        assert_eq!(format_bytes(250 * 1024), "250 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024 + 300 * 1024), "3.3 MB");
    }

    #[test]
    fn search_matches_any_part_of_the_name() {
        assert!(matches_query("KELVRA Capture 2026-12-12 101010.png", "12-12"));
        assert!(matches_query("Screenshot 2026.png", "SCREEN"));
        assert!(matches_query("x.png", "  "));
        assert!(!matches_query("x.png", "y"));
    }

    #[test]
    fn the_library_lists_each_capture_once_and_imports_only_when_asked() {
        let root = std::env::temp_dir().join(format!("kelvra-capture-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shots = root.join("Screenshots");
        let old = root.join("Old");
        std::fs::create_dir_all(&shots).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        for (dir, name) in [(&shots, "KELVRA Capture 1.png"), (&shots, "Screenshot 2026.png"), (&shots, "KELVRA Capture 2.png.part"), (&old, "KELVRA Capture 0.png"), (&old, "holiday.png"), (&shots, "KELVRA Recording 1.mp4")] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let folders = vec![shots.clone(), old.clone(), shots.clone()];
        let names = |import: bool| {
            let (files, _) = scan(&folders, Some(&shots), import, 100);
            let mut n: Vec<String> = files.iter().map(|(p, _, _, imp)| format!("{}{}", p.file_name().unwrap().to_string_lossy(), if *imp { " (imported)" } else { "" })).collect();
            n.sort();
            n
        };
        assert_eq!(names(false), vec!["KELVRA Capture 0.png", "KELVRA Capture 1.png", "KELVRA Recording 1.mp4"]);
        assert_eq!(names(true), vec!["KELVRA Capture 0.png", "KELVRA Capture 1.png", "KELVRA Recording 1.mp4", "Screenshot 2026.png (imported)"]);
        let _ = std::fs::remove_dir_all(root);
    }
}
