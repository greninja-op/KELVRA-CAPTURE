//! The video player: one window per video, each on its own thread, with KELVRA controls in a bottom bar (play and
//! pause, a seek track with a trim range, mute) and actions (save the current frame as PNG, export the range as an
//! MP4 clip or a GIF).
//!
//! Playback uses the Media Foundation Media Engine (`IMFMediaEngine`) in frame-server mode: the engine decodes
//! video and plays the sound itself, keeping them in sync, and hands out each new frame on request. A small thread
//! waits for every display refresh (`DwmFlush`) and asks the window to check for a new frame; the window copies it
//! into a WIC bitmap at the size it is shown, then into a GDI surface, and paints it with the controls in one
//! double-buffered pass. This keeps everything in the window drawn by KELVRA code (toasts can sit over the video)
//! and needs no Direct3D swap chain. Decoding is done in software, which is fine for screen recordings; very large
//! videos (4K at 60 fps) may drop frames on slow PCs.
//!
//! Exports run on worker threads with `crate::video` and report back with a toast.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::{w, Interface, BSTR, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::ui::{self, Fonts, Hits, Kind};
use crate::video::{self, VideoInfo};

/// A media engine event: `wparam` is the event code.
const WM_APP_EVENT: u32 = WM_APP + 60;
/// The display refreshed: check for a new frame.
const WM_APP_TICK: u32 = WM_APP + 61;
/// A worker finished: `lparam` is a `Box<Done>`.
const WM_APP_DONE: u32 = WM_APP + 62;

const TIMER_TOAST: usize = 1;

/// Shortest trim range, in seconds.
const MIN_RANGE: f64 = 0.05;
/// GIF frame rate and width.
const GIF_FPS: u32 = 12;
const GIF_WIDTH: u32 = 720;

/// Opens `path` in a new player window and returns at once. Each call opens its own window on its own thread, so
/// it is safe to call from the app's UI thread.
pub fn open(path: &Path) {
    let path = path.to_path_buf();
    let _ = std::thread::Builder::new().name("kelvra-player".into()).spawn(move || run(path));
}

fn run(path: PathBuf) {
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let mf = MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok();
        if create_window(&path, true, true).is_ok() {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        STATE.with(|s| s.borrow_mut().take());
        if mf {
            let _ = MFShutdown();
        }
        if com {
            CoUninitialize();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Play,
    Track,
    In,
    Out,
    SetStart,
    SetEnd,
    Clear,
    Mute,
    SaveFrame,
    Gif,
    Clip,
    Close,
}

impl Hit {
    fn focusable(self) -> bool {
        !matches!(self, Hit::Track | Hit::In | Hit::Out)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Drag {
    Seek,
    In,
    Out,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Job {
    Frame,
    Clip,
    Gif,
}

struct Done {
    job: Job,
    result: Result<PathBuf, String>,
}

/// Media engine events, forwarded to the window thread.
#[windows::core::implement(IMFMediaEngineNotify)]
struct Notify {
    hwnd: isize,
}

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _param1: usize, _param2: u32) -> windows::core::Result<()> {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_APP_EVENT, WPARAM(event as usize), LPARAM(0));
        }
        Ok(())
    }
}

struct State {
    hwnd: HWND,
    fonts: Fonts,
    path: PathBuf,
    info: Option<VideoInfo>,
    error: Option<String>,
    engine: Option<IMFMediaEngine>,
    wic: Option<IWICImagingFactory>,
    bitmap: Option<IWICBitmap>,
    frame: Option<Dib>,
    /// Copy the current frame again even without a new one (the window was resized).
    stale: bool,
    native: (u32, u32),
    duration: f64,
    range: Option<(f64, f64)>,
    drag: Option<Drag>,
    resume_after_drag: bool,
    /// The time shown while dragging, before the engine has caught up.
    scrub: f64,
    press: Option<Hit>,
    hits: Hits<Hit>,
    track: RECT,
    video_area: RECT,
    toast: Option<String>,
    busy: Option<Job>,
    back: Option<Dib>,
    tracking_mouse: bool,
    stop: Arc<AtomicBool>,
    tick_pending: Arc<AtomicBool>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

// ---------------------------------------------------------------------------------------------------------------
// Pure logic.

/// `m:ss.t` (or `h:mm:ss.t`), tenths of a second, as a player shows times.
fn clock(t: f64) -> String {
    let tenths = (t.max(0.0) * 10.0).round() as u64;
    let (s, d) = (tenths / 10, tenths % 10);
    if s >= 3600 {
        format!("{}:{:02}:{:02}.{d}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}.{d}", s / 60, s % 60)
    }
}

/// `m:ss` for the title.
fn whole_clock(t: f64) -> String {
    let s = t.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The range after Set start at `pos`. The end moves to the end of the video when it would come before the start.
fn with_start(range: Option<(f64, f64)>, pos: f64, duration: f64) -> Option<(f64, f64)> {
    let (_, b) = range.unwrap_or((0.0, duration));
    let a = pos.clamp(0.0, duration);
    let b = if b - a < MIN_RANGE { duration } else { b };
    if b - a < MIN_RANGE {
        return range;
    }
    Some((a, b))
}

/// The range after Set end at `pos`. The start moves to the beginning when it would come after the end.
fn with_end(range: Option<(f64, f64)>, pos: f64, duration: f64) -> Option<(f64, f64)> {
    let (a, _) = range.unwrap_or((0.0, duration));
    let b = pos.clamp(0.0, duration);
    let a = if b - a < MIN_RANGE { 0.0 } else { a };
    if b - a < MIN_RANGE {
        return range;
    }
    Some((a, b))
}

/// What an export covers: the range, or the whole video.
fn span(range: Option<(f64, f64)>, duration: f64) -> (f64, f64) {
    range.unwrap_or((0.0, duration))
}

fn gif_allowed(range: Option<(f64, f64)>, duration: f64) -> bool {
    let (a, b) = span(range, duration);
    b - a <= video::GIF_MAX_SECONDS + 1e-6 && b - a > 0.0
}

fn file_label(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------------------
// Window.

fn create_window(path: &Path, visible: bool, autoplay: bool) -> Result<HWND, String> {
    let info = video::info(path);
    let name = file_label(path);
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
            lpszClassName: w!("KelvraCapturePlayer"),
            ..Default::default()
        };
        // Registered once per process; later calls fail harmlessly.
        RegisterClassExW(&class);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("KelvraCapturePlayer"),
            &HSTRING::from(name.as_str()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1100,
            720,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The player window could not open: {e}"))?;
        ui::dark_title_bar(hwnd);
        let dpi = GetDpiForWindow(hwnd);
        let scale = if dpi > 0 { dpi as f64 / 96.0 } else { 1.0 };
        let fonts = Fonts::new(scale);

        let (info, error) = match info {
            Ok(i) => (Some(i), None),
            Err(e) => (None, Some(e)),
        };
        if let Some(i) = info {
            let title = format!("{name}  \u{b7}  {}", whole_clock(i.duration));
            let _ = SetWindowTextW(hwnd, &HSTRING::from(title.as_str()));
        }
        place(hwnd, &fonts, info.map(|i| (i.width, i.height)));

        let stop = Arc::new(AtomicBool::new(false));
        let tick_pending = Arc::new(AtomicBool::new(false));
        let mut st = State {
            hwnd,
            fonts,
            path: path.to_path_buf(),
            info,
            error,
            engine: None,
            wic: None,
            bitmap: None,
            frame: None,
            stale: false,
            native: info.map(|i| (i.width, i.height)).unwrap_or((0, 0)),
            duration: info.map(|i| i.duration).unwrap_or(0.0),
            range: None,
            drag: None,
            resume_after_drag: false,
            scrub: 0.0,
            press: None,
            hits: Hits::default(),
            track: RECT::default(),
            video_area: RECT::default(),
            toast: None,
            busy: None,
            back: None,
            tracking_mouse: false,
            stop: stop.clone(),
            tick_pending: tick_pending.clone(),
        };
        if st.error.is_none() {
            match start_engine(hwnd, path, autoplay, !visible) {
                Ok((engine, wic)) => {
                    st.engine = Some(engine);
                    st.wic = Some(wic);
                    start_pump(hwnd, stop, tick_pending);
                }
                Err(e) => st.error = Some(e),
            }
        }
        STATE.with(|s| *s.borrow_mut() = Some(st));
        if visible {
            // The first ShowWindow in a process may take the launcher's show state; the second always shows it.
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(hwnd)
    }
}

/// Sizes the window to show the video at up to 80% of the work area it opens on, centred.
fn place(hwnd: HWND, f: &Fonts, video: Option<(u32, u32)>) {
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let work = if GetMonitorInfoW(mon, &mut mi).as_bool() { mi.rcWork } else { ui::rect(0, 0, 1280, 800) };
        let (aw, ah) = (work.right - work.left, work.bottom - work.top);
        let (vw, vh) = video.unwrap_or((1280, 720));
        let max = ui::rect(0, 0, aw * 8 / 10, ah * 8 / 10 - bar_height(f));
        let shown = ui::fit(max, vw as i32, vh as i32, false);
        let cw = (shown.right - shown.left).max(f.px(900));
        let ch = (shown.bottom - shown.top).max(f.px(360)) + bar_height(f);
        let mut wr = ui::rect(0, 0, cw, ch);
        let _ = AdjustWindowRectEx(&mut wr, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE::default());
        let (ww, wh) = ((wr.right - wr.left).min(aw), (wr.bottom - wr.top).min(ah));
        let _ = SetWindowPos(hwnd, None, work.left + (aw - ww) / 2, work.top + (ah - wh) / 2, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn bar_height(f: &Fonts) -> i32 {
    f.px(100)
}

fn start_engine(hwnd: HWND, path: &Path, autoplay: bool, muted: bool) -> Result<(IMFMediaEngine, IWICImagingFactory), String> {
    let fail = |e: windows::core::Error| format!("This video cannot be played on this PC: {}", e.message().trim_end_matches(['.', ' ', '\r', '\n']));
    unsafe {
        let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).map_err(fail)?;
        let attrs = attrs.ok_or("This video cannot be played on this PC.")?;
        let notify: IMFMediaEngineNotify = Notify { hwnd: hwnd.0 as isize }.into();
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify).map_err(fail)?;
        attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32).map_err(fail)?;
        let engine = factory.CreateInstance(0, &attrs).map_err(fail)?;
        engine.SetMuted(muted).map_err(fail)?;
        engine.SetAutoPlay(autoplay).map_err(fail)?;
        engine.SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC).map_err(fail)?;
        engine.SetSource(&BSTR::from(path.to_string_lossy().as_ref())).map_err(fail)?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
        Ok((engine, wic))
    }
}

/// Wakes the window once per display refresh while it exists. At most one tick is queued at a time.
fn start_pump(hwnd: HWND, stop: Arc<AtomicBool>, pending: Arc<AtomicBool>) {
    let raw = hwnd.0 as isize;
    let _ = std::thread::Builder::new().name("kelvra-player-pump".into()).spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            if unsafe { DwmFlush() }.is_err() {
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
            if !pending.swap(true, Ordering::SeqCst) && unsafe { PostMessageW(Some(HWND(raw as *mut _)), WM_APP_TICK, WPARAM(0), LPARAM(0)) }.is_err() {
                return;
            }
        }
    });
}

fn invalidate(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn redraw() {
    if let Some(h) = with_state(|st| st.hwnd) {
        invalidate(h);
    }
}

fn toast(msg: impl Into<String>) {
    if let Some(hwnd) = with_state(|st| {
        st.toast = Some(msg.into());
        st.hwnd
    }) {
        unsafe {
            SetTimer(Some(hwnd), TIMER_TOAST, 3200, None);
        }
        invalidate(hwnd);
    }
}

impl State {
    fn position(&self) -> f64 {
        if self.drag.is_some() {
            return self.scrub;
        }
        self.engine.as_ref().map(|e| unsafe { e.GetCurrentTime() }).filter(|t| t.is_finite()).unwrap_or(0.0)
    }

    fn playing(&self) -> bool {
        self.engine.as_ref().map(|e| unsafe { !e.IsPaused().as_bool() }).unwrap_or(false)
    }

    fn muted(&self) -> bool {
        self.engine.as_ref().map(|e| unsafe { e.GetMuted().as_bool() }).unwrap_or(false)
    }

    fn has_audio(&self) -> bool {
        self.info.map(|i| i.has_audio).unwrap_or(false)
    }

    fn seek(&self, t: f64, exact: bool) {
        let Some(e) = self.engine.as_ref() else { return };
        let t = t.clamp(0.0, self.duration.max(0.0));
        unsafe {
            if !exact {
                if let Ok(ex) = e.cast::<IMFMediaEngineEx>() {
                    if ex.SetCurrentTimeEx(t, MF_MEDIA_ENGINE_SEEK_MODE_APPROXIMATE).is_ok() {
                        return;
                    }
                }
            }
            let _ = e.SetCurrentTime(t);
        }
    }

    fn pause(&self) {
        if let Some(e) = self.engine.as_ref() {
            unsafe {
                let _ = e.Pause();
            }
        }
    }

    fn toggle_play(&self) {
        let Some(e) = self.engine.as_ref() else { return };
        unsafe {
            if self.playing() {
                let _ = e.Pause();
            } else {
                // At the end, Play starts again from the beginning.
                if e.IsEnded().as_bool() || self.position() >= self.duration - 0.05 {
                    let _ = e.SetCurrentTime(0.0);
                }
                let _ = e.Play();
            }
        }
    }

    fn step_frame(&self, forward: bool) {
        let Some(e) = self.engine.as_ref() else { return };
        self.pause();
        unsafe {
            if let Ok(ex) = e.cast::<IMFMediaEngineEx>() {
                let _ = ex.FrameStep(forward);
            }
        }
    }

    /// Copies the newest frame from the engine when there is one (or when `stale`). Returns whether it did.
    fn pull_frame(&mut self) -> bool {
        let Some(engine) = self.engine.clone() else { return false };
        let mut pts = 0i64;
        let fresh = unsafe { (Interface::vtable(&engine).OnVideoStreamTick)(Interface::as_raw(&engine), &mut pts) } == S_OK;
        if !fresh && !(self.stale && self.frame.is_some()) {
            return false;
        }
        if self.native.0 == 0 {
            let (mut w, mut h) = (0u32, 0u32);
            if unsafe { engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)) }.is_err() || w == 0 || h == 0 {
                return false;
            }
            self.native = (w, h);
        }
        let shown = ui::fit(self.video_area, self.native.0 as i32, self.native.1 as i32, true);
        let (dw, dh) = (shown.right - shown.left, shown.bottom - shown.top);
        if dw <= 0 || dh <= 0 {
            return false;
        }
        self.stale = false;
        transfer(self, &engine, dw as u32, dh as u32).is_ok()
    }
}

/// Media engine frame to a WIC bitmap of `w` x `h`, then to the window's frame surface.
fn transfer(st: &mut State, engine: &IMFMediaEngine, w: u32, h: u32) -> Result<(), String> {
    let wic = st.wic.as_ref().ok_or("No imaging")?;
    unsafe {
        let size_ok = st.bitmap.as_ref().and_then(|b| {
            let (mut bw, mut bh) = (0u32, 0u32);
            b.GetSize(&mut bw, &mut bh).ok().map(|_| (bw, bh) == (w, h))
        });
        if size_ok != Some(true) {
            st.bitmap = Some(wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppBGRA, WICBitmapCacheOnLoad).map_err(|e| e.message())?);
        }
        let bitmap = st.bitmap.as_ref().ok_or("No bitmap")?;
        let dst = ui::rect(0, 0, w as i32, h as i32);
        let border = MFARGB { rgbBlue: 0x18, rgbGreen: 0x19, rgbRed: 0x1A, rgbAlpha: 255 };
        engine.TransferVideoFrame(bitmap, None, &dst, Some(&border)).map_err(|e| e.message())?;
        let lock = bitmap.Lock(&WICRect { X: 0, Y: 0, Width: w as i32, Height: h as i32 }, WICBitmapLockRead.0 as u32).map_err(|e| e.message())?;
        let stride = lock.GetStride().map_err(|e| e.message())? as usize;
        let mut len = 0u32;
        let mut data: *mut u8 = std::ptr::null_mut();
        lock.GetDataPointer(&mut len, &mut data).map_err(|e| e.message())?;
        let row = w as usize * 4;
        if data.is_null() || stride < row || (len as usize) < stride * (h as usize - 1) + row {
            return Err("Unexpected frame layout".into());
        }
        if st.frame.as_ref().map(|d| (d.width, d.height)) != Some((w as i32, h as i32)) {
            st.frame = Dib::new(w as i32, h as i32);
        }
        let dib = st.frame.as_ref().ok_or("No memory for the frame")?;
        for y in 0..h as usize {
            std::ptr::copy_nonoverlapping(data.add(y * stride), dib.bits.add(y * row), row);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Drawing.

fn paint(st: &mut State, dc: HDC, client: RECT) {
    let f = &st.fonts;
    st.hits.clear();
    let (w, h) = (client.right, client.bottom);
    let bar_h = bar_height(f);
    st.video_area = ui::rect(0, 0, w, (h - bar_h).max(0));
    gdi::fill(dc, st.video_area, gdi::BG_PANEL);

    if let Some(err) = st.error.clone() {
        let f = &st.fonts;
        let cx = w / 2;
        let cy = st.video_area.bottom / 2;
        let tw = f.px(560).min(w - f.px(48));
        gdi::text(dc, "This video cannot be played", ui::rect(cx - tw / 2, cy - f.px(56), cx + tw / 2, cy - f.px(24)), gdi::TEXT, f.title, ui::CENTER);
        gdi::text(dc, &err, ui::rect(cx - tw / 2, cy - f.px(12), cx + tw / 2, cy + f.px(60)), gdi::TEXT_2, f.body, ui::WRAP);
        let bar = ui::rect(0, h - bar_h, w, h);
        ui::bar(dc, bar, false);
        let bw = ui::button_width(f, dc, "Close", Kind::Secondary);
        ui::button(f, dc, &mut st.hits, w - f.px(20) - bw, bar.top + (bar_h - f.px(36)) / 2, "Close", Hit::Close, Kind::Secondary, false);
        return;
    }

    if let Some(dib) = st.frame.as_ref() {
        let shown = ui::fit(st.video_area, st.native.0.max(1) as i32, st.native.1.max(1) as i32, true);
        ui::blit(dc, dib, shown, ui::rect(0, 0, dib.width, dib.height));
    }

    let bar = ui::rect(0, h - bar_h, w, h);
    ui::bar(dc, bar, false);
    paint_track(st, dc, bar);
    paint_controls(st, dc, bar);

    if let Some(msg) = st.toast.clone() {
        ui::toast(&st.fonts, dc, st.video_area, &msg);
    }
}

fn paint_track(st: &mut State, dc: HDC, bar: RECT) {
    let f = &st.fonts;
    let pad = f.px(20);
    let row = ui::rect(pad, bar.top + f.px(10), bar.right - pad, bar.top + f.px(38));
    let dur = st.duration.max(0.001);
    let pos = st.position();
    let range = st.range.map(|(a, b)| (a / dur, b / dur));
    let track = ui::slider(f, dc, row, pos / dur, range);
    st.track = track;
    st.hits.push(row, Hit::Track);
    if let Some((a, b)) = range {
        let cy = (row.top + row.bottom) / 2;
        let width = (track.right - track.left) as f64;
        for (frac, hit) in [(a, Hit::In), (b, Hit::Out)] {
            let x = track.left + (width * frac.clamp(0.0, 1.0)) as i32;
            let hot = st.hits.hover == Some(hit) || st.drag == Some(if hit == Hit::In { Drag::In } else { Drag::Out });
            let color = if hot { gdi::TEXT } else { gdi::TEXT_2 };
            let (hw, hh) = (f.px(3), f.px(10));
            gdi::rounded(dc, ui::rect(x - hw, cy - hh, x + hw, cy + hh), color, color, f.px(4));
            st.hits.push(ui::rect(x - f.px(8), row.top, x + f.px(8), row.bottom), hit);
        }
    }
}

fn paint_controls(st: &mut State, dc: HDC, bar: RECT) {
    let y = bar.top + f_px(st, 48);
    let gap = f_px(st, 8);
    let playing = st.playing();
    let muted = st.muted();
    let has_audio = st.has_audio();
    let pos = st.position();
    let dur = st.duration;
    let range = st.range;
    let busy = st.busy;
    let f = &st.fonts;
    let hits = &mut st.hits;

    // Playback, on the left.
    let mut x = f.px(20);
    x += ui::button(f, dc, hits, x, y, if playing { "Pause" } else { "Play" }, Hit::Play, Kind::Secondary, false) + f.px(14);
    let time = format!("{} / {}", clock(pos), clock(dur));
    let (tw, _) = gdi::measure(dc, &time, f.mono);
    gdi::text(dc, &time, ui::rect(x, y, x + tw + 2, y + f.px(36)), gdi::TEXT_2, f.mono, ui::LEFT);
    x += tw + f.px(18);
    x += ui::button(f, dc, hits, x, y, "Set start", Hit::SetStart, Kind::Ghost, false) + gap / 2;
    x += ui::button(f, dc, hits, x, y, "Set end", Hit::SetEnd, Kind::Ghost, false) + gap / 2;
    if range.is_some() {
        x += ui::button(f, dc, hits, x, y, "Clear range", Hit::Clear, Kind::Ghost, false) + gap / 2;
    }
    if has_audio {
        ui::button(f, dc, hits, x, y, if muted { "Unmute" } else { "Mute" }, Hit::Mute, Kind::Ghost, false);
    }

    // Actions, on the right.
    let mut rx = bar.right - f.px(20);
    let idle = busy.is_none();
    let clip_kind = if range.is_some() { Kind::Primary } else { Kind::Secondary };
    rx -= ui::button_state(f, dc, hits, rx, y, "Export clip", Hit::Clip, clip_kind, true, idle) + gap;
    let gif_ok = gif_allowed(range, dur);
    rx -= ui::button_state(f, dc, hits, rx, y, "Export GIF", Hit::Gif, Kind::Secondary, true, idle && gif_ok) + gap;
    if !gif_ok {
        let reason = "GIF needs 30 s or less";
        let (rw, _) = gdi::measure(dc, reason, f.small);
        gdi::text(dc, reason, ui::rect(rx - rw - 2, y, rx, y + f.px(36)), gdi::TEXT_3, f.small, ui::RIGHT);
        rx -= rw + f.px(14);
    }
    rx -= ui::button_state(f, dc, hits, rx, y, "Save frame", Hit::SaveFrame, Kind::Ghost, true, idle) + gap;
    if let Some(job) = busy {
        let label = match job {
            Job::Frame => "Saving frame",
            Job::Clip => "Exporting clip",
            Job::Gif => "Exporting GIF",
        };
        let (lw, _) = gdi::measure(dc, label, f.small);
        let width = lw + f.px(16);
        ui::status(f, dc, rx - width - f.px(4), y + f.px(18), gdi::STATUS_BLOCKED, label);
    }
}

fn f_px(st: &State, v: i32) -> i32 {
    st.fonts.px(v)
}

// ---------------------------------------------------------------------------------------------------------------
// Actions.

fn activate(hit: Hit) {
    let close = with_state(|st| {
        match hit {
            Hit::Play => st.toggle_play(),
            Hit::SetStart => set_range_edge(st, true),
            Hit::SetEnd => set_range_edge(st, false),
            Hit::Clear => {
                st.range = None;
                st.hits.focus = None;
            }
            Hit::Mute => {
                if let Some(e) = st.engine.as_ref() {
                    let m = st.muted();
                    unsafe {
                        let _ = e.SetMuted(!m);
                    }
                }
            }
            Hit::SaveFrame => start_job(st, Job::Frame),
            Hit::Clip => start_job(st, Job::Clip),
            Hit::Gif => start_job(st, Job::Gif),
            Hit::Close => return true,
            Hit::Track | Hit::In | Hit::Out => {}
        }
        false
    })
    .unwrap_or(false);
    if close {
        close_window();
    }
    redraw();
}

fn close_window() {
    if let Some(h) = with_state(|st| st.hwnd) {
        unsafe {
            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn set_range_edge(st: &mut State, start: bool) {
    let pos = st.position();
    let next = if start { with_start(st.range, pos, st.duration) } else { with_end(st.range, pos, st.duration) };
    let msg = match next {
        Some((a, b)) if next != st.range => format!("Range {} to {}", clock(a), clock(b)),
        _ if start => "The start must come before the end.".to_string(),
        _ => "The end must come after the start.".to_string(),
    };
    st.range = next;
    let hwnd = st.hwnd;
    st.toast = Some(msg);
    unsafe {
        SetTimer(Some(hwnd), TIMER_TOAST, 3200, None);
    }
}

fn start_job(st: &mut State, job: Job) {
    if st.busy.is_some() || st.engine.is_none() {
        return;
    }
    let (a, b) = span(st.range, st.duration);
    if job == Job::Gif && !gif_allowed(st.range, st.duration) {
        return;
    }
    st.busy = Some(job);
    let path = st.path.clone();
    let pos = st.position();
    let raw = st.hwnd.0 as isize;
    let _ = std::thread::Builder::new().name("kelvra-player-export".into()).spawn(move || {
        let result = match job {
            Job::Frame => save_frame(&path, pos),
            Job::Clip => {
                let out = video::derived_name(&path, "clip", "mp4");
                video::trim(&path, &out, a, b).map(|_| out)
            }
            Job::Gif => {
                let out = video::derived_name(&path, "GIF", "gif");
                video::to_gif(&path, &out, a, b, GIF_FPS, GIF_WIDTH).map(|_| out)
            }
        };
        let done = Box::into_raw(Box::new(Done { job, result }));
        unsafe {
            if PostMessageW(Some(HWND(raw as *mut _)), WM_APP_DONE, WPARAM(0), LPARAM(done as isize)).is_err() {
                drop(Box::from_raw(done));
            }
        }
    });
}

/// The frame at `pos` as `KELVRA Capture <stamp>.png` next to the video.
fn save_frame(path: &Path, pos: f64) -> Result<PathBuf, String> {
    let folder = path.parent().map(Path::to_path_buf).ok_or("The video's folder is not available.")?;
    let (px, w, h) = video::frame_at(path, pos)?;
    let png = crate::save::encode_png(&px, w, h)?;
    let name = crate::save::file_name(&crate::save::stamp_now(), |n| folder.join(n).exists());
    crate::save::write_atomic(&folder, &name, &png)
}

fn finished(done: Done) {
    with_state(|st| st.busy = None);
    let msg = match done.result {
        Ok(p) => format!("Saved {}", file_label(&p)),
        Err(e) => match done.job {
            Job::Frame => format!("The frame was not saved. {e}"),
            Job::Clip => format!("The clip was not exported. {e}"),
            Job::Gif => format!("The GIF was not exported. {e}"),
        },
    };
    toast(msg);
}

fn engine_event(event: u32) {
    let e = event as i32;
    with_state(|st| {
        if e == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 || e == MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE.0 {
            if let Some(engine) = st.engine.as_ref() {
                let d = unsafe { engine.GetDuration() };
                if d.is_finite() && d > 0.0 {
                    st.duration = d;
                }
                let (mut w, mut h) = (0u32, 0u32);
                if unsafe { engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)) }.is_ok() && w > 0 && h > 0 {
                    st.native = (w, h);
                }
            }
        } else if e == MF_MEDIA_ENGINE_EVENT_ERROR.0 {
            let code = st.engine.as_ref().and_then(|en| unsafe { en.GetError() }.ok()).map(|err| unsafe { err.GetErrorCode() }).unwrap_or(0);
            st.error = Some(
                match code as i32 {
                    c if c == MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED.0 => "Its format is not supported by Windows on this PC.",
                    c if c == MF_MEDIA_ENGINE_ERR_DECODE.0 => "The file may be damaged: it could not be decoded.",
                    c if c == MF_MEDIA_ENGINE_ERR_NETWORK.0 => "The file could not be read. It may have been moved or deleted.",
                    _ => "Windows reported an error while playing it.",
                }
                .to_string(),
            );
        }
    });
    redraw();
}

// ---------------------------------------------------------------------------------------------------------------
// Input.

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

fn key(vk: VIRTUAL_KEY) {
    let shift = key_down(VK_SHIFT);
    let mut fire: Option<Hit> = None;
    let mut close = false;
    with_state(|st| {
        if st.error.is_some() {
            close = matches!(vk, VK_ESCAPE | VK_RETURN);
            return;
        }
        let pos = st.position();
        match vk {
            VK_ESCAPE => close = true,
            VK_SPACE => st.toggle_play(),
            VK_LEFT | VK_RIGHT => {
                let forward = vk == VK_RIGHT;
                if shift {
                    st.step_frame(forward);
                } else {
                    st.seek(pos + if forward { 5.0 } else { -5.0 }, true);
                }
            }
            VK_HOME => st.seek(0.0, true),
            VK_END => st.seek(st.duration, true),
            VK_I => set_range_edge(st, true),
            VK_O => set_range_edge(st, false),
            VK_TAB => st.hits.cycle(shift, |h| h.focusable()),
            VK_RETURN => fire = st.hits.focus,
            _ => {}
        }
    });
    if close {
        close_window();
    } else if let Some(h) = fire {
        activate(h);
    }
    redraw();
}

/// Seconds at client x on the track.
fn track_time(st: &State, x: i32) -> f64 {
    ui::slider_value(st.track, x) * st.duration
}

fn drag_to(st: &mut State, x: i32) {
    let t = track_time(st, x);
    match st.drag {
        Some(Drag::Seek) => {
            st.scrub = t;
            st.seek(t, false);
        }
        Some(Drag::In) => {
            if let Some((_, b)) = st.range {
                let a = t.clamp(0.0, (b - MIN_RANGE).max(0.0));
                st.range = Some((a, b));
                st.scrub = a;
                st.seek(a, false);
            }
        }
        Some(Drag::Out) => {
            if let Some((a, _)) = st.range {
                let b = t.clamp((a + MIN_RANGE).min(st.duration), st.duration);
                st.range = Some((a, b));
                st.scrub = b;
                st.seek(b, false);
            }
        }
        None => {}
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
            with_state(|st| {
                let (w, h) = (client.right.max(1), client.bottom.max(1));
                if st.back.as_ref().map(|b| (b.width, b.height)) != Some((w, h)) {
                    st.back = Dib::new(w, h);
                }
                if let Some(back) = st.back.take() {
                    paint(st, back.dc, client);
                    let _ = BitBlt(dc, 0, 0, w, h, Some(back.dc), 0, 0, SRCCOPY);
                    st.back = Some(back);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_APP_TICK => {
            let repaint = with_state(|st| {
                st.tick_pending.store(false, Ordering::SeqCst);
                let fresh = st.pull_frame();
                fresh || st.playing() || st.drag.is_some()
            })
            .unwrap_or(false);
            if repaint {
                invalidate(hwnd);
            }
            return LRESULT(0);
        }
        WM_APP_EVENT => {
            engine_event(wp.0 as u32);
            return LRESULT(0);
        }
        WM_APP_DONE => {
            let done = Box::from_raw(lp.0 as *mut Done);
            finished(*done);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let p = ui::point(lp);
            with_state(|st| {
                if !st.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    st.tracking_mouse = TrackMouseEvent(&mut tme).is_ok();
                }
                if st.drag.is_some() {
                    drag_to(st, p.x);
                    invalidate(hwnd);
                    return;
                }
                let hover = st.hits.at(p);
                if hover != st.hits.hover {
                    st.hits.hover = hover;
                    invalidate(hwnd);
                }
            });
            return LRESULT(0);
        }
        0x02A3 => {
            // WM_MOUSELEAVE
            with_state(|st| {
                st.tracking_mouse = false;
                st.hits.hover = None;
            });
            invalidate(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let p = ui::point(lp);
            let _ = SetFocus(Some(hwnd));
            with_state(|st| {
                let hit = st.hits.at(p);
                st.hits.focus = hit.filter(|h| h.focusable());
                let drag = match hit {
                    Some(Hit::Track) => Some(Drag::Seek),
                    Some(Hit::In) => Some(Drag::In),
                    Some(Hit::Out) => Some(Drag::Out),
                    _ => None,
                };
                if let Some(d) = drag {
                    st.resume_after_drag = st.playing();
                    st.pause();
                    st.scrub = st.position();
                    st.drag = Some(d);
                    drag_to(st, p.x);
                } else {
                    st.press = hit;
                }
            });
            let _ = SetCapture(hwnd);
            invalidate(hwnd);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let p = ui::point(lp);
            let fire = with_state(|st| {
                if let Some(d) = st.drag.take() {
                    if d == Drag::Seek {
                        st.seek(st.scrub, true);
                    }
                    if st.resume_after_drag {
                        if let Some(e) = st.engine.as_ref() {
                            let _ = e.Play();
                        }
                    }
                    st.resume_after_drag = false;
                    return None;
                }
                let pressed = st.press.take()?;
                (st.hits.at(p) == Some(pressed)).then_some(pressed)
            })
            .flatten();
            if let Some(h) = fire {
                activate(h);
            }
            invalidate(hwnd);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                let cursor = match with_state(|st| st.hits.hover).flatten() {
                    Some(Hit::In) | Some(Hit::Out) => IDC_SIZEWE,
                    Some(_) => IDC_HAND,
                    None => IDC_ARROW,
                };
                SetCursor(Some(LoadCursorW(None, cursor).unwrap_or_default()));
                return LRESULT(1);
            }
        }
        WM_KEYDOWN => {
            key(VIRTUAL_KEY(wp.0 as u16));
            return LRESULT(0);
        }
        WM_TIMER => {
            if wp.0 == TIMER_TOAST {
                let _ = KillTimer(Some(hwnd), TIMER_TOAST);
                with_state(|st| st.toast = None);
                invalidate(hwnd);
            }
            return LRESULT(0);
        }
        WM_SIZE => {
            with_state(|st| st.stale = true);
            invalidate(hwnd);
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            let scale = with_state(|st| st.fonts.scale).unwrap_or(1.0);
            info.ptMinTrackSize = POINT { x: (900.0 * scale) as i32, y: (420.0 * scale) as i32 };
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let dpi = (wp.0 & 0xFFFF) as f64;
            let suggested = &*(lp.0 as *const RECT);
            with_state(|st| {
                st.fonts = Fonts::new(dpi / 96.0);
                st.stale = true;
            });
            let _ = SetWindowPos(hwnd, None, suggested.left, suggested.top, suggested.right - suggested.left, suggested.bottom - suggested.top, SWP_NOZORDER | SWP_NOACTIVATE);
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_TOAST);
            let engine = with_state(|st| {
                st.stop.store(true, Ordering::SeqCst);
                st.engine.take()
            })
            .flatten();
            if let Some(e) = engine {
                let _ = e.Shutdown();
            }
            STATE.with(|s| s.borrow_mut().take());
            PostQuitMessage(0);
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
    fn times_read_like_a_player() {
        assert_eq!(clock(0.0), "0:00.0");
        assert_eq!(clock(65.26), "1:05.3");
        assert_eq!(clock(3725.0), "1:02:05.0");
        assert_eq!(whole_clock(4.4), "0:04");
    }

    #[test]
    fn range_edges_keep_the_start_before_the_end() {
        assert_eq!(with_start(None, 1.0, 4.0), Some((1.0, 4.0)));
        assert_eq!(with_end(Some((1.0, 4.0)), 3.0, 4.0), Some((1.0, 3.0)));
        // A start after the end pushes the end to the end of the video.
        assert_eq!(with_start(Some((1.0, 2.0)), 3.0, 4.0), Some((3.0, 4.0)));
        // An end before the start pulls the start to the beginning.
        assert_eq!(with_end(Some((2.0, 4.0)), 1.0, 4.0), Some((0.0, 1.0)));
        // A start at the very end cannot make a range.
        assert_eq!(with_start(None, 4.0, 4.0), None);
        assert!(gif_allowed(None, 20.0) && !gif_allowed(None, 40.0) && gif_allowed(Some((5.0, 35.0)), 40.0));
    }

    /// Pumps this thread's messages until `done` or the timeout.
    fn pump(secs: u64, done: impl Fn() -> bool) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed().as_secs() < secs {
            if done() {
                return true;
            }
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        done()
    }

    /// Plays the synthetic video in a hidden, muted window, seeks, steps a frame, sets a range and paints the
    /// window into a PNG at `target/player-render.png` for a visual check.
    #[test]
    fn the_player_shows_frames_off_screen() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        gdi::load_fonts();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("test-media-player-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("KELVRA Recording test.mp4");
        video::write_test_video(&src, 4, 640, 360, true).unwrap();

        let hwnd = create_window(&src, false, false).unwrap();
        let (cw, ch) = (1100, 720);
        unsafe {
            let mut wr = ui::rect(0, 0, cw, ch);
            let _ = AdjustWindowRectEx(&mut wr, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE::default());
            let _ = SetWindowPos(hwnd, None, -32000, -32000, wr.right - wr.left, wr.bottom - wr.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        let client = ui::rect(0, 0, cw, ch);
        let render = |name: &str| {
            let dib = Dib::new(cw, ch).unwrap();
            with_state(|st| paint(st, dib.dc, client));
            let px = unsafe { std::slice::from_raw_parts(dib.bits, (cw * ch * 4) as usize) }.to_vec();
            let png = crate::save::encode_png(&px, cw as u32, ch as u32).unwrap();
            std::fs::write(Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(name), png).unwrap();
            px
        };
        // Lay out once so the video area is known.
        render("player-render-empty.png");
        assert!(with_state(|st| st.error.clone()).flatten().is_none(), "{:?}", with_state(|st| st.error.clone()));
        assert!(pump(15, || with_state(|st| st.duration > 3.9).unwrap_or(false)), "metadata did not load");
        with_state(|st| st.seek(1.5, true));
        let got_frame = pump(15, || with_state(|st| st.frame.is_some() && (st.position() - 1.5).abs() < 0.05).unwrap_or(false));
        assert!(got_frame, "no frame after seeking; position {:?}", with_state(|st| st.position()));
        // Let the seeked frame arrive.
        pump(1, || false);
        let before = with_state(|st| st.position()).unwrap();
        with_state(|st| st.step_frame(true));
        pump(3, || with_state(|st| st.position() > before + 0.01).unwrap_or(false));
        let after = with_state(|st| st.position()).unwrap();
        assert!(after > before && after - before < 0.1, "frame step moved from {before} to {after}");
        with_state(|st| st.step_frame(false));
        pump(3, || with_state(|st| st.position() < after - 0.01).unwrap_or(false));
        let back = with_state(|st| st.position()).unwrap();
        println!("frame step: {before} -> {after} -> {back}");
        with_state(|st| {
            st.range = Some((1.0, 3.0));
            st.toast = Some("Range 0:01.0 to 0:03.0".into());
        });
        pump(1, || false);
        let px = render("player-render.png");
        // The block is coral somewhere in the video area.
        let coral = px.chunks_exact(4).filter(|p| p[2] > 190 && (100..140).contains(&p[1]) && p[0] < 120).count();
        assert!(coral > 1000, "coral pixels {coral}");
        // A long video without a range: GIF is refused with a reason, and an export is running.
        with_state(|st| {
            st.duration = 40.0;
            st.range = None;
            st.toast = None;
            st.busy = Some(Job::Clip);
        });
        render("player-render-long.png");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
