//! KELVRA Capture: a standalone Windows screenshot app.
//!
//! PrtScn opens the region selector; Win+PrtScn saves the full screen. Each capture is saved (by default to the
//! Windows Screenshots folder), optionally copied to the clipboard as an image, and shown on the screen edge, where it
//! can be dragged into a browser, an editor, a chat or a terminal as a real file. The main window holds the Library,
//! the Viewer and Settings; every shortcut can be changed there.
//!
//! The app runs in the notification area and works with KELVRA Bench closed. One copy runs at a time per user;
//! starting it again asks the running copy to act: `--snip` (region), `--fullscreen`, `--show-stack`, or no argument
//! to open the main window. `--background` (used at sign-in) starts in the tray only.

#![windows_subsystem = "windows"]

mod gdi;
// Shared with Bench's capture module; a few helpers are only used there.
#[allow(dead_code)]
mod geometry;
mod hook;
mod import;
mod keys;
mod layout;
mod library;
mod media;
mod overlay;
mod save;
mod screen;
mod scroll;
mod settings;
mod share;
mod startup;
mod target;
mod thumbs;
#[allow(dead_code)]
mod ui;
mod editor;
mod editor_ops;
#[allow(dead_code)]
mod ocr;
mod player;
mod record;
mod tools;
#[allow(dead_code)]
mod video;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::OleInitialize;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use keys::Action;
use settings::Settings;

const WM_APP_TRAY: u32 = WM_APP + 10;
/// Sent by a second copy started with `--show-stack`.
const WM_APP_SHOW_STACK: u32 = WM_APP + 11;
/// A notice from another thread. `lparam` is a `Box<String>`.
const WM_APP_NOTIFY: u32 = WM_APP + 12;
/// Sent by a second copy started without arguments (the Start Menu shortcut): open the main window.
const WM_APP_OPEN: u32 = WM_APP + 13;
/// A scrolling capture is stitched. `lparam` is a `Box<(overlay::Snip, Vec<u32>)>` (image and seam rows).
const WM_APP_SCROLL_REVIEW: u32 = WM_APP + 14;

const TIMER_DELAYED: usize = 7;

/// The host window, for threads that need to post back to it.
static HOST: AtomicIsize = AtomicIsize::new(0);

const TRAY_ID: u32 = 1;

const ID_OPEN_APP: usize = 99;
const ID_ACTION_BASE: usize = 100;
const ID_OPEN_FOLDER: usize = 120;
const ID_SETTINGS: usize = 121;
const ID_TOGGLE_STARTUP: usize = 122;
const ID_EXIT: usize = 199;

static ICON_BYTES: &[u8] = include_bytes!("../assets/kelvra.ico");

/// Where a capture came from. Only new captures are copied to the clipboard; imports never replace it.
#[derive(Clone, Copy, PartialEq)]
enum Source {
    Capture,
}

struct App {
    hwnd: HWND,
    settings: Settings,
    taskbar_created: u32,
    /// The last save failure, shown in the Library with Retry and Use the Windows folder.
    save_error: Option<String>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn settings() -> Settings {
    APP.with(|a| a.borrow().as_ref().map(|a| a.settings.clone()).unwrap_or_default())
}

/// The folder new captures are saved to: the chosen one, or the Windows Screenshots folder.
fn folder(s: &Settings) -> PathBuf {
    if s.folder.trim().is_empty() {
        save::default_folder()
    } else {
        PathBuf::from(&s.folder)
    }
}

/// Every folder the Library lists: the save folder, earlier save folders, and the Windows Screenshots folder when
/// importing is on. No duplicates.
fn library_folders(s: &Settings) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![folder(s)];
    for f in &s.library_folders {
        out.push(PathBuf::from(f));
    }
    if s.import_windows_screenshots {
        if let Some(shots) = save::screenshots_folder() {
            out.push(shots);
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| seen.insert(p.display().to_string().to_lowercase()));
    out
}

fn save_error() -> Option<String> {
    APP.with(|a| a.borrow().as_ref().and_then(|a| a.save_error.clone()))
}

fn set_save_error(e: Option<String>) {
    APP.with(|a| {
        if let Some(app) = a.borrow_mut().as_mut() {
            app.save_error = e;
        }
    });
}

fn load_icon(size: i32) -> HICON {
    unsafe {
        let offset = LookupIconIdFromDirectoryEx(ICON_BYTES.as_ptr(), true, size, size, LR_DEFAULTCOLOR);
        if offset > 0 && (offset as usize) < ICON_BYTES.len() {
            if let Ok(icon) = CreateIconFromResourceEx(&ICON_BYTES[offset as usize..], true, 0x0003_0000, size, size, LR_DEFAULTCOLOR) {
                return icon;
            }
        }
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    }
}

fn copy_wide<const N: usize>(dst: &mut [u16; N], s: &str) {
    let wide: Vec<u16> = s.encode_utf16().take(N - 1).collect();
    dst[..wide.len()].copy_from_slice(&wide);
    dst[wide.len()] = 0;
}

fn tray_add(hwnd: HWND) {
    unsafe {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: load_icon(GetSystemMetrics(SM_CXSMICON)),
            ..Default::default()
        };
        copy_wide(&mut data.szTip, "KELVRA Capture: press PrtScn to capture");
        let _ = Shell_NotifyIconW(NIM_ADD, &data);
    }
}

fn tray_remove(hwnd: HWND) {
    unsafe {
        let data = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: TRAY_ID, ..Default::default() };
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

/// A short notification from the tray icon, for errors, copy results and the first-run hint.
pub(crate) fn notify(title: &str, body: &str) {
    let hwnd = APP.with(|a| a.borrow().as_ref().map(|a| a.hwnd));
    let Some(hwnd) = hwnd else { return };
    unsafe {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            uFlags: NIF_INFO,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, body);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

/// Applies settings that live outside this struct: shortcut bindings, the import watcher and the stack timer.
fn apply(s: &Settings) {
    hook::set_bindings(keys::effective(&s.bindings));
    import::set_enabled(s.import_windows_screenshots);
    thumbs::set_hide_after(s.hide_after_seconds);
}

/// A notice from any thread: posted to the host window, shown from the UI thread.
pub(crate) fn notify_later(text: String) {
    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
    let boxed = Box::into_raw(Box::new(text));
    unsafe {
        if PostMessageW(Some(host), WM_APP_NOTIFY, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

/// Crops screen rectangle `rect` out of a fresh screen frame and saves it.
fn shot_of(rect: Option<RECT>, what: &str) {
    let frame = match screen::capture() {
        Ok(f) => f,
        Err(e) => return notify("KELVRA Capture", &e),
    };
    let whole = RECT { left: frame.x, top: frame.y, right: frame.x + frame.width as i32, bottom: frame.y + frame.height as i32 };
    match overlay::crop_screen(&frame, rect.unwrap_or(whole)) {
        Some(s) => snip_done(Some(s), Source::Capture),
        None => notify("KELVRA Capture", &format!("{what} could not be captured.")),
    }
}

/// Runs a scrolling capture on its own thread and posts the result like a snip.
fn start_scroll(target: overlay::ScrollTarget) {
    let host = HOST.load(Ordering::Relaxed);
    let _ = std::thread::Builder::new().name("kelvra-capture-scroll".into()).spawn(move || {
        // Let the overlay disappear from the screen before the first copy.
        std::thread::sleep(std::time::Duration::from_millis(250));
        let result = scroll::run_with_seams(HWND(target.hwnd as *mut _), target.area, target.scale);
        match result {
            // The stitched page opens in the seam review first; Save there posts it as a snip.
            Ok(pair) => {
                let boxed = Box::into_raw(Box::new(pair));
                unsafe {
                    if PostMessageW(Some(HWND(host as *mut _)), WM_APP_SCROLL_REVIEW, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                        drop(Box::from_raw(boxed));
                    }
                }
            }
            Err(e) => {
                notify_later(e);
                let boxed = Box::into_raw(Box::new(None::<overlay::Snip>));
                unsafe {
                    if PostMessageW(Some(HWND(host as *mut _)), overlay::WM_APP_SNIP_DONE, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                        drop(Box::from_raw(boxed));
                    }
                }
            }
        }
    });
}

fn start_snip(hwnd: HWND) {
    if overlay::is_open() {
        return;
    }
    // The stack is normally excluded from capture. Where Windows cannot do that, it is hidden for the freeze.
    let hidden = thumbs::hide_for_capture();
    if hidden {
        // Let the desktop repaint without it before the frame is taken.
        unsafe {
            let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        }
    }
    let result = overlay::open(hwnd);
    if hidden {
        thumbs::show_after_capture();
    }
    if let Err(e) = result {
        notify("KELVRA Capture", &e);
    }
}

/// Runs one shortcut or menu action.
fn run_action(hwnd: HWND, action: Action) {
    match action {
        Action::Region => start_snip(hwnd),
        Action::Fullscreen => {
            if !overlay::is_open() {
                shot_of(None, "The screen");
            }
        }
        Action::Window => shot_of(Some(target::foreground()), "That window"),
        Action::RepeatRegion => {
            let last = overlay::last_region().or_else(|| settings().last_region.map(|r| RECT { left: r[0], top: r[1], right: r[2], bottom: r[3] }));
            match last {
                Some(r) => shot_of(Some(r), "That region"),
                None => start_snip(hwnd),
            }
        }
        Action::Delayed => unsafe {
            notify("Capture in 3 seconds", "Get the screen ready. The region selector opens in 3 seconds.");
            SetTimer(Some(hwnd), TIMER_DELAYED, 3000, None);
        },
        Action::CaptureMenu => show_menu(hwnd),
        Action::ShowTray => {
            let s = settings();
            if let Err(e) = thumbs::reopen(s.thumbnails_right, &folder(&s)) {
                notify("KELVRA Capture", &e);
            }
        }
        Action::OpenLibrary => library::open(),
        Action::Freeform => {
            if !overlay::is_open() {
                tools::freeform(hwnd);
            }
        }
        Action::Record => {
            if record::is_recording() {
                record::stop();
            } else {
                record::choose_and_start(hwnd, record_options(&settings()));
            }
        }
        Action::ColorPicker => tools::color_picker(),
        Action::Ruler => tools::ruler(),
    }
}

unsafe extern "system" fn self_test_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// Runs a 3 s recording of the primary display into `folder` and checks it. Returns "OK ..." or the problem.
fn self_test_record(folder: &std::path::Path) -> String {
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(self_test_proc),
            hInstance: instance.into(),
            lpszClassName: w!("KelvraCaptureSelfTest"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let Ok(host) = CreateWindowExW(WINDOW_EX_STYLE::default(), w!("KelvraCaptureSelfTest"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance.into()), None) else {
            return "FAIL no host window".into();
        };
        let display = RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: GetSystemMetrics(SM_CYSCREEN) };
        let opts = record::Options { mic: false, system_audio: true, cursor: true, fps: 30, folder: folder.to_path_buf() };
        if let Err(e) = record::start(host, record::Area::Display(display), opts, false) {
            return format!("FAIL start: {e}");
        }
        std::thread::sleep(std::time::Duration::from_millis(3000));
        record::stop();
        // Wait for the worker's result.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut msg = MSG::default();
        while std::time::Instant::now() < deadline {
            while PeekMessageW(&mut msg, Some(host), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == record::WM_APP_RECORD_DONE {
                    let result = *Box::from_raw(msg.lParam.0 as *mut Result<PathBuf, String>);
                    return match result {
                        Ok(path) => {
                            let info = video::info(&path);
                            let frame = video::frame_at(&path, 1.0);
                            let text = match (&info, &frame) {
                                (Ok(i), Ok((px, w, h))) => {
                                    let lit = px.chunks_exact(4).filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 30).count();
                                    let ok = i.duration > 2.3 && i.duration < 3.8 && *w == i.width && lit > 0;
                                    format!(
                                        "{} duration {:.2}s size {}x{} audio {} frame {}x{} lit {:.1}% screen {}x{}",
                                        if ok { "OK" } else { "FAIL" },
                                        i.duration,
                                        i.width,
                                        i.height,
                                        i.has_audio,
                                        w,
                                        h,
                                        lit as f64 * 100.0 / (*w as f64 * *h as f64),
                                        display.right,
                                        display.bottom
                                    )
                                }
                                (Err(e), _) | (_, Err(e)) => format!("FAIL read: {e}"),
                            };
                            // The recording shows the user's screen: never keep it.
                            let _ = std::fs::remove_file(&path);
                            text
                        }
                        Err(e) => format!("FAIL record: {e}"),
                    };
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        "FAIL no result in 30 s".into()
    }
}

fn record_options(s: &Settings) -> record::Options {
    record::Options { mic: s.record_mic, system_audio: s.record_system_audio, cursor: s.record_cursor, fps: s.record_fps, folder: folder(s) }
}

/// A recording finished: show its first frame on the stack and refresh the Library.
fn recording_done(result: Result<PathBuf, String>) {
    library::capture_finished();
    match result {
        Ok(path) => {
            let s = settings();
            match video::frame_at(&path, 0.0) {
                Ok((px, w, h)) => {
                    if let Err(e) = thumbs::push(path.clone(), &px, w, h, s.thumbnails_right) {
                        notify("Recording saved", &e);
                    }
                }
                Err(_) => notify("Recording saved", &path.display().to_string()),
            }
            library::refresh(true);
        }
        Err(e) => notify("The recording was not saved", &e),
    }
}

/// Saves a finished capture. On failure nothing is saved anywhere else: the error is shown with Retry and "Use the
/// Windows Screenshots folder".
fn snip_done(snip: Option<overlay::Snip>, source: Source) {
    let Some(snip) = snip else { return };
    let s = settings();
    let dir = folder(&s);
    let png = match save::encode_png_alpha(&snip.bgra, snip.width, snip.height, snip.alpha) {
        Ok(p) => p,
        Err(e) => return notify("The capture was not saved", &e),
    };
    let name = save::file_name(&save::stamp_now(), |n| dir.join(n).exists());
    import::mark_ours(&dir.join(&name));
    let path = match save::write_atomic(&dir, &name, &png) {
        Ok(p) => p,
        Err(e) => {
            set_save_error(Some(e.clone()));
            library::save_failed(&e, snip);
            return notify("The capture was not saved", &format!("{e} Open KELVRA Capture to retry or use the Windows Screenshots folder."));
        }
    };
    set_save_error(None);
    if let Some(r) = overlay::last_region() {
        if s.last_region != Some([r.left, r.top, r.right, r.bottom]) {
            update_settings(|s| s.last_region = Some([r.left, r.top, r.right, r.bottom]));
        }
    }
    let hwnd = APP.with(|a| a.borrow().as_ref().map(|a| a.hwnd)).unwrap_or_default();
    if s.copy_after_capture && source == Source::Capture {
        if let Err(e) = share::copy_image(hwnd, &snip.bgra, snip.width, snip.height, Some(&png)) {
            notify("Saved, but not copied", &e);
        }
    }
    if let Err(e) = thumbs::push(path, &snip.bgra, snip.width, snip.height, s.thumbnails_right) {
        notify("Saved", &e);
    }
    library::refresh(true);
}

/// Shows a screenshot Windows saved itself on the stack. Nothing is copied or written.
fn imported(path: PathBuf) {
    let s = settings();
    match share::read_bgra(&path) {
        Ok((px, w, h, _)) => {
            if let Err(e) = thumbs::push(path, &px, w, h, s.thumbnails_right) {
                notify("KELVRA Capture", &e);
            }
            library::refresh(true);
        }
        Err(e) => notify("A Windows screenshot could not be imported", &e),
    }
}

fn update_settings(change: impl FnOnce(&mut Settings)) {
    let next = APP.with(|a| {
        let mut b = a.borrow_mut();
        let app = b.as_mut()?;
        change(&mut app.settings);
        Some(app.settings.clone())
    });
    if let Some(s) = next {
        apply(&s);
        if let Err(e) = settings::save(&s) {
            notify("KELVRA Capture", &e);
        }
        library::refresh(false);
    }
}

fn show_menu(hwnd: HWND) {
    let startup_on = startup::enabled();
    let bindings = keys::effective(&settings().bindings);
    let menu_actions = [Action::Region, Action::Fullscreen, Action::Window, Action::Freeform, Action::RepeatRegion, Action::Delayed, Action::Record, Action::ColorPicker, Action::Ruler, Action::ShowTray];
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING | MF_DEFAULT, ID_OPEN_APP, w!("Open KELVRA Capture"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        for a in menu_actions {
            let keys = bindings[a.index()].1.map(|c| format!("\t{}", c.display())).unwrap_or_default();
            let label = windows::core::HSTRING::from(format!("{}{keys}", a.label()));
            let _ = AppendMenuW(m, MF_STRING, ID_ACTION_BASE + a.index(), &label);
        }
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, ID_OPEN_FOLDER, w!("Open captures folder"));
        let _ = AppendMenuW(m, MF_STRING, ID_SETTINGS, w!("Settings"));
        let check = if startup_on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(m, check, ID_TOGGLE_STARTUP, w!("Start Capture when I sign in"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, ID_EXIT, w!("Exit KELVRA Capture"));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(m);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        match chosen.0 as usize {
            ID_OPEN_APP => library::open(),
            id if (ID_ACTION_BASE..ID_ACTION_BASE + keys::ACTIONS.len()).contains(&id) => run_action(hwnd, keys::ACTIONS[id - ID_ACTION_BASE]),
            ID_OPEN_FOLDER => {
                let dir = folder(&settings());
                let _ = std::fs::create_dir_all(&dir);
                share::open(&dir);
            }
            ID_SETTINGS => library::open_settings(),
            ID_TOGGLE_STARTUP => {
                if let Err(e) = startup::set(!startup_on) {
                    notify("KELVRA Capture", &e);
                }
                library::refresh(false);
            }
            ID_EXIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        }
    }
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        hook::WM_APP_SNIP => {
            if let Some(a) = keys::ACTIONS.get(wp.0) {
                run_action(hwnd, *a);
            }
            return LRESULT(0);
        }
        hook::WM_APP_KEYS_RECORDED => {
            library::keys_recorded((wp.0 != usize::MAX).then(|| hook::unpack(wp.0)));
            return LRESULT(0);
        }
        hook::WM_APP_KEYS_TESTED => {
            if let Some(a) = keys::ACTIONS.get(wp.0) {
                library::keys_tested(*a);
            }
            return LRESULT(0);
        }
        import::WM_APP_IMPORTED => {
            let path = Box::from_raw(lp.0 as *mut PathBuf);
            imported(*path);
            return LRESULT(0);
        }
        overlay::WM_APP_SCROLL => {
            let target = Box::from_raw(lp.0 as *mut overlay::ScrollTarget);
            start_scroll(*target);
            return LRESULT(0);
        }
        WM_APP_NOTIFY => {
            let text = Box::from_raw(lp.0 as *mut String);
            notify("KELVRA Capture", &text);
            return LRESULT(0);
        }
        overlay::WM_APP_SNIP_DONE => {
            let boxed = Box::from_raw(lp.0 as *mut Option<overlay::Snip>);
            snip_done(*boxed, Source::Capture);
            library::capture_finished();
            return LRESULT(0);
        }
        WM_APP_OPEN => {
            library::open();
            return LRESULT(0);
        }
        WM_APP_SCROLL_REVIEW => {
            let pair = Box::from_raw(lp.0 as *mut (overlay::Snip, Vec<u32>));
            let (snip, seams) = *pair;
            tools::review_scroll(hwnd, snip, seams);
            return LRESULT(0);
        }
        record::WM_APP_RECORD_DONE => {
            let result = Box::from_raw(lp.0 as *mut Result<PathBuf, String>);
            recording_done(*result);
            return LRESULT(0);
        }
        record::WM_APP_RECORD_STATE => {
            library::refresh(false);
            return LRESULT(0);
        }
        WM_APP_SHOW_STACK => {
            run_action(hwnd, Action::ShowTray);
            return LRESULT(0);
        }
        WM_TIMER if wp.0 == TIMER_DELAYED => {
            let _ = KillTimer(Some(hwnd), TIMER_DELAYED);
            start_snip(hwnd);
            return LRESULT(0);
        }
        WM_APP_TRAY => {
            match (lp.0 & 0xFFFF) as u32 {
                WM_LBUTTONUP => start_snip(hwnd),
                WM_LBUTTONDBLCLK => library::open(),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            hook::uninstall();
            tray_remove(hwnd);
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {
            let restart = APP.with(|a| a.borrow().as_ref().map(|a| a.taskbar_created));
            if restart == Some(msg) && msg != 0 {
                // Explorer restarted: put the tray icon back.
                tray_add(hwnd);
                return LRESULT(0);
            }
        }
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn main() {
    let has = |flag: &str| std::env::args().any(|a| a == flag);
    let ask_snip = has("--snip");
    let ask_full = has("--fullscreen");
    let ask_stack = has("--show-stack");
    // Sign-in start (the Run key) passes --background: tray only. A plain start, as from the Start Menu, opens the
    // main window.
    let background = has("--background");
    let ask_open = !ask_snip && !ask_full && !ask_stack && !background;
    // Test mode: --render-library <folder> <out.png> <width> <height> <grid|list|viewer> [scroll]. Renders the window
    // off screen with that folder as the only Library folder. No shortcuts, tray icon or settings changes.
    let args: Vec<String> = std::env::args().collect();
    // Test mode: --self-test-record <folder> <report.txt>. Records the primary display for 3 s (system sound on, no
    // controls, nothing shown), checks the MP4 with the video reader, writes a report, and deletes the recording.
    if let Some(i) = args.iter().position(|a| a == "--self-test-record") {
        let folder = PathBuf::from(args.get(i + 1).cloned().unwrap_or_default());
        let report = PathBuf::from(args.get(i + 2).cloned().unwrap_or_default());
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let text = self_test_record(&folder);
        let _ = std::fs::write(&report, &text);
        std::process::exit(if text.starts_with("OK") { 0 } else { 1 });
    }
    if let Some(i) = args.iter().position(|a| a == "--render-library") {
        let get = |k: usize| args.get(i + k).cloned().unwrap_or_default();
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = OleInitialize(None);
        }
        gdi::load_fonts();
        let mut s = Settings { folder: get(1), import_windows_screenshots: false, ..settings::load() };
        s.library_folders.clear();
        APP.with(|a| *a.borrow_mut() = Some(App { hwnd: HWND::default(), settings: s, taskbar_created: 0, save_error: None }));
        let result = library::render_to_png(std::path::Path::new(&get(2)), get(3).parse().unwrap_or(1200), get(4).parse().unwrap_or(800), &get(5), get(6).parse().unwrap_or(0));
        std::process::exit(if result.is_ok() { 0 } else { 1 });
    }
    unsafe {
        // Physical pixels everywhere, so a selection matches the saved pixels on scaled and mixed-DPI displays.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        // One copy per user session, whoever starts it (Start Menu, sign-in, Bench), so shortcuts have one owner.
        let _mutex = CreateMutexW(None, false, w!("Local\\KelvraCaptureSingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(other) = FindWindowW(w!("KelvraCaptureHost"), PCWSTR::null()) {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                if ask_snip {
                    let _ = PostMessageW(Some(other), hook::WM_APP_SNIP, WPARAM(Action::Region.index()), LPARAM(0));
                }
                if ask_full {
                    let _ = PostMessageW(Some(other), hook::WM_APP_SNIP, WPARAM(Action::Fullscreen.index()), LPARAM(0));
                }
                if ask_stack {
                    let _ = PostMessageW(Some(other), WM_APP_SHOW_STACK, WPARAM(0), LPARAM(0));
                }
                if ask_open {
                    let _ = PostMessageW(Some(other), WM_APP_OPEN, WPARAM(0), LPARAM(0));
                }
            }
            return;
        }

        // OLE for native file drag, Copy File and the folder picker.
        let _ = OleInitialize(None);
        gdi::load_fonts();

        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_proc),
            hInstance: instance.into(),
            lpszClassName: w!("KelvraCaptureHost"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("KelvraCaptureHost"),
            w!("KELVRA Capture"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        ) else {
            MessageBoxW(None, w!("KELVRA Capture could not start."), w!("KELVRA Capture"), MB_ICONERROR);
            return;
        };

        HOST.store(hwnd.0 as isize, Ordering::Relaxed);
        let mut s = settings::load();
        let first_run = !settings::config_dir().join("settings.json").exists();
        let migrated = settings::migrate(&mut s, save::legacy_folder());
        if let Some(r) = s.last_region {
            overlay::set_last_region(Some(RECT { left: r[0], top: r[1], right: r[2], bottom: r[3] }));
        }
        apply(&s);
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        APP.with(|a| *a.borrow_mut() = Some(App { hwnd, settings: s.clone(), taskbar_created, save_error: None }));
        if first_run || migrated {
            let _ = settings::save(&s);
        }
        tray_add(hwnd);
        import::start(hwnd);

        match hook::install(hwnd) {
            Ok(()) if first_run => notify("KELVRA Capture is running", "Press PrtScn, then drag to capture an area."),
            Ok(()) => {}
            Err(e) => notify("Shortcuts are not available", &format!("{e} Use the tray icon to capture.")),
        }
        // Keeps the sign-in entry pointing at this copy, with --background.
        startup::refresh();
        if ask_snip {
            start_snip(hwnd);
        }
        if ask_full {
            run_action(hwnd, Action::Fullscreen);
        }
        if ask_open {
            library::open();
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
