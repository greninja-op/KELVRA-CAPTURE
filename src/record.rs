//! Screen recording: a region, a window or a whole display to an MP4 (H.264 video, AAC sound).
//!
//! - `choose_and_start` shows a picker on a frozen, dimmed copy of the screen: drag a region, click a window, or
//!   click a display. Esc cancels.
//! - Frames are copied from the screen with GDI at the chosen rate on one worker thread, which also owns the Media
//!   Foundation sink writer and the WASAPI sound clients (system sound by loopback, and the microphone). Everything
//!   that touches the writer stays on that thread.
//! - Timestamps come from one monotonic clock with pauses removed. Sound is written by sample count against the same
//!   clock, padded with silence when a device has nothing (loopback sends no packets while nothing plays), so picture
//!   and sound stay in step.
//! - A small KELVRA control bar (timer, Pause, Mic, System sound, Stop) and a thin coral frame around the area are
//!   excluded from capture, so they never appear in the video.
//! - The file is written as `<name>.mp4.part` and renamed on success; a failed recording leaves nothing behind.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::ui::{self, Fonts, Hits, Kind};

/// Posted to the host when a recording has been written. `lparam` is a `Box<Result<PathBuf, String>>`.
pub const WM_APP_RECORD_DONE: u32 = WM_APP + 40;
/// Posted to the host when recording starts (`wparam` 1) or stops (`wparam` 0).
pub const WM_APP_RECORD_STATE: u32 = WM_APP + 41;

/// What to record and how.
#[derive(Clone, Debug)]
pub struct Options {
    pub mic: bool,
    pub system_audio: bool,
    pub cursor: bool,
    pub fps: u32,
    pub folder: PathBuf,
}

/// The recorded area, in physical screen pixels.
#[derive(Clone, Copy, Debug)]
pub enum Area {
    Region(RECT),
    /// A top-level window, followed as it moves.
    Window(isize),
    Display(RECT),
}

const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// Sound is written this far behind the clock, so devices have delivered their packets by then.
const AUDIO_LAG: f64 = 0.15;

static RECORDING: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static PAUSED: AtomicBool = AtomicBool::new(false);
static MIC_ON: AtomicBool = AtomicBool::new(true);
static SYS_ON: AtomicBool = AtomicBool::new(true);
static HAS_MIC: AtomicBool = AtomicBool::new(false);
static HAS_SYS: AtomicBool = AtomicBool::new(false);
static BAR: AtomicIsize = AtomicIsize::new(0);
static FRAME: AtomicIsize = AtomicIsize::new(0);

/// The recording clock: real time minus pauses.
#[derive(Clone, Copy)]
struct Clock {
    start: Instant,
    paused_total: Duration,
    paused_at: Option<Instant>,
}

impl Clock {
    fn new(now: Instant) -> Clock {
        Clock { start: now, paused_total: Duration::ZERO, paused_at: None }
    }

    fn active(&self, now: Instant) -> Duration {
        let paused = self.paused_total + self.paused_at.map(|p| now.saturating_duration_since(p)).unwrap_or_default();
        now.saturating_duration_since(self.start).saturating_sub(paused)
    }

    fn pause(&mut self, now: Instant) {
        if self.paused_at.is_none() {
            self.paused_at = Some(now);
        }
    }

    fn resume(&mut self, now: Instant) {
        if let Some(p) = self.paused_at.take() {
            self.paused_total += now.saturating_duration_since(p);
        }
    }
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);

pub fn is_recording() -> bool {
    RECORDING.load(Ordering::SeqCst)
}

/// Time recorded so far, pauses excluded.
pub fn elapsed() -> Duration {
    CLOCK.lock().ok().and_then(|c| c.map(|c| c.active(Instant::now()))).unwrap_or_default()
}

/// Ends the recording. The file is finished on the worker, which then posts `WM_APP_RECORD_DONE`.
pub fn stop() {
    STOP.store(true, Ordering::SeqCst);
}

fn set_paused(on: bool) {
    PAUSED.store(on, Ordering::SeqCst);
    if let Ok(mut c) = CLOCK.lock() {
        if let Some(c) = c.as_mut() {
            if on {
                c.pause(Instant::now());
            } else {
                c.resume(Instant::now());
            }
        }
    }
}

/// Rounds a size down to an even number of pixels, as H.264 requires, and at least 2.
fn even(v: i32) -> u32 {
    ((v.max(2) as u32) / 2) * 2
}

/// `KELVRA Recording <stamp>.mp4`, with ` (2)` and so on when taken.
fn recording_name(stamp: &str, taken: impl Fn(&str) -> bool) -> String {
    let base = format!("KELVRA Recording {stamp}");
    let first = format!("{base}.mp4");
    if !taken(&first) {
        return first;
    }
    (2..10_000).map(|n| format!("{base} ({n}).mp4")).find(|n| !taken(n)).unwrap_or_else(|| format!("{base} (x).mp4"))
}

/// Adds `b` into `a` sample by sample, clamped to 16 bits.
fn mix_into(a: &mut [i32], b: &[i16]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x += *y as i32;
    }
}

fn clamp16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// How many stereo frames should have been written by `active` seconds of recording.
fn audio_target(active: f64) -> u64 {
    (((active - AUDIO_LAG).max(0.0)) * RATE as f64) as u64
}

// ---------------------------------------------------------------------------------------------------------------
// Sound.

/// One WASAPI source converted by Windows to 48 kHz stereo 16-bit.
struct AudioSource {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    queue: std::collections::VecDeque<i16>,
}

impl AudioSource {
    fn open(flow: EDataFlow) -> Option<AudioSource> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole).ok()?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: CHANNELS as u16,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * CHANNELS as u32 * 2,
                nBlockAlign: (CHANNELS * 2) as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if flow == eRender {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            // A one-second buffer: the worker reads it every frame.
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 10_000_000, 0, &fmt, None).ok()?;
            let capture: IAudioCaptureClient = client.GetService().ok()?;
            client.Start().ok()?;
            Some(AudioSource { client, capture, queue: std::collections::VecDeque::new() })
        }
    }

    /// Moves every waiting packet into the queue. Keeps at most half a second, dropping the oldest.
    fn drain(&mut self) {
        unsafe {
            while let Ok(n) = self.capture.GetNextPacketSize() {
                if n == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                    break;
                }
                let count = frames as usize * CHANNELS;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    self.queue.extend(std::iter::repeat_n(0i16, count));
                } else {
                    let samples = std::slice::from_raw_parts(data as *const i16, count);
                    self.queue.extend(samples.iter().copied());
                }
                let _ = self.capture.ReleaseBuffer(frames);
            }
        }
        let max = RATE as usize * CHANNELS / 2;
        while self.queue.len() > max {
            self.queue.pop_front();
        }
    }

    /// Takes up to `n` samples, padding with silence.
    fn take(&mut self, n: usize) -> Vec<i16> {
        let mut out: Vec<i16> = self.queue.drain(..n.min(self.queue.len())).collect();
        out.resize(n, 0);
        out
    }
}

impl Drop for AudioSource {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Frames.

fn window_bounds(hwnd: HWND) -> Option<RECT> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        let got = DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32);
        if got.is_err() && GetWindowRect(hwnd, &mut r).is_err() {
            return None;
        }
        Some(r)
    }
}

/// The screen rectangle to copy for this frame, `w` x `h`. A window keeps its first size; a resized window is cut or
/// padded at the bottom right. `None` when the window has closed or been minimised.
fn frame_rect(area: Area, w: u32, h: u32) -> Option<RECT> {
    let r = match area {
        Area::Region(r) | Area::Display(r) => r,
        Area::Window(hwnd) => window_bounds(HWND(hwnd as *mut _))?,
    };
    Some(RECT { left: r.left, top: r.top, right: r.left + w as i32, bottom: r.top + h as i32 })
}

fn draw_cursor(dc: HDC, origin: POINT) {
    unsafe {
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut ci).is_err() || ci.flags != CURSOR_SHOWING || ci.hCursor.is_invalid() {
            return;
        }
        let mut info = ICONINFO::default();
        let icon = HICON(ci.hCursor.0);
        let (hx, hy) = if GetIconInfo(icon, &mut info).is_ok() {
            if !info.hbmMask.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
            }
            if !info.hbmColor.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
            }
            (info.xHotspot as i32, info.yHotspot as i32)
        } else {
            (0, 0)
        };
        let _ = DrawIconEx(dc, ci.ptScreenPos.x - hx - origin.x, ci.ptScreenPos.y - hy - origin.y, icon, 0, 0, 0, None, DI_NORMAL);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The worker.

fn post_done(host: isize, result: Result<PathBuf, String>) {
    let boxed = Box::into_raw(Box::new(result));
    unsafe {
        let host = HWND(host as *mut _);
        let _ = PostMessageW(Some(host), WM_APP_RECORD_STATE, WPARAM(0), LPARAM(0));
        if PostMessageW(Some(host), WM_APP_RECORD_DONE, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

fn worker(host: isize, area: Area, w: u32, h: u32, opts: Options, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    let _mf = match crate::video::MfSession::start() {
        Ok(m) => m,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = std::fs::create_dir_all(&opts.folder);
    let name = recording_name(&crate::save::stamp_now(), |n| opts.folder.join(n).exists());
    let path = opts.folder.join(&name);
    let part = opts.folder.join(format!("{name}.part"));
    let started = AtomicBool::new(false);
    let result = (|| -> Result<(), String> {
        let sys = if opts.system_audio { AudioSource::open(eRender) } else { None };
        let mic = if opts.mic { AudioSource::open(eCapture) } else { None };
        HAS_SYS.store(sys.is_some(), Ordering::SeqCst);
        HAS_MIC.store(mic.is_some(), Ordering::SeqCst);
        let writer = crate::video::mp4_writer(&part)?;
        let fps = opts.fps.clamp(5, 60);
        let vs = crate::video::add_h264(&writer, &MFVideoFormat_RGB32, w, h, (fps, 1), Some(w as i32 * 4))?;
        let mut sys = sys;
        let mut mic = mic;
        let aus = if sys.is_some() || mic.is_some() { Some(crate::video::add_aac(&writer, RATE, CHANNELS as u32)?) } else { None };
        unsafe { writer.BeginWriting() }.map_err(|e| format!("The recording could not start: {}", e.message()))?;
        let dib = Dib::new(w as i32, h as i32).ok_or("Not enough memory to record.")?;
        let now = Instant::now();
        *CLOCK.lock().map_err(|_| "The recording clock failed.")? = Some(Clock::new(now));
        started.store(true, Ordering::SeqCst);
        let _ = ready.send(Ok(()));
        let frame_len = Duration::from_secs_f64(1.0 / fps as f64);
        let mut next = now;
        let mut written_audio: u64 = 0;
        let mut last_video: Option<f64> = None;
        let screen = unsafe { GetDC(None) };
        let len = (w * h * 4) as usize;
        let werr = |e: windows::core::Error| format!("The recording stopped: {}", e.message());
        let mut end_reason: Option<String> = None;
        while !STOP.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now < next {
                std::thread::sleep(next - now);
            }
            next += frame_len;
            if Instant::now() > next + frame_len * 4 {
                // Fell far behind (a slow copy): skip ahead instead of bursting.
                next = Instant::now() + frame_len;
            }
            let active = elapsed().as_secs_f64();
            if let Some(s) = sys.as_mut() {
                s.drain();
            }
            if let Some(m) = mic.as_mut() {
                m.drain();
            }
            if PAUSED.load(Ordering::SeqCst) {
                // Nothing is written; sound that arrives while paused is thrown away.
                if let Some(s) = sys.as_mut() {
                    s.queue.clear();
                }
                if let Some(m) = mic.as_mut() {
                    m.queue.clear();
                }
                continue;
            }
            let Some(r) = frame_rect(area, w, h) else {
                end_reason = Some("The recorded window was closed or minimised, so the recording ended.".into());
                break;
            };
            unsafe {
                gdi::fill(dib.dc, RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }, gdi::rgb(0, 0, 0));
                let _ = BitBlt(dib.dc, 0, 0, w as i32, h as i32, Some(screen), r.left, r.top, SRCCOPY);
                if opts.cursor {
                    draw_cursor(dib.dc, POINT { x: r.left, y: r.top });
                }
                let _ = GdiFlush();
            }
            let px = unsafe { std::slice::from_raw_parts(dib.bits, len) };
            let t = match last_video {
                Some(p) if active <= p => p + 1.0 / fps as f64,
                _ => active,
            };
            let sample = crate::video::copy_sample(px, t, 1.0 / fps as f64)?;
            unsafe { writer.WriteSample(vs, &sample) }.map_err(werr)?;
            last_video = Some(t);
            if let Some(a) = aus {
                let target = audio_target(active);
                if target > written_audio {
                    let n = (target - written_audio) as usize * CHANNELS;
                    let mut mix = vec![0i32; n];
                    if let Some(s) = sys.as_mut() {
                        let take = s.take(n);
                        if SYS_ON.load(Ordering::SeqCst) {
                            mix_into(&mut mix, &take);
                        }
                    }
                    if let Some(m) = mic.as_mut() {
                        let take = m.take(n);
                        if MIC_ON.load(Ordering::SeqCst) {
                            mix_into(&mut mix, &take);
                        }
                    }
                    let mut bytes = Vec::with_capacity(n * 2);
                    for v in mix {
                        bytes.extend_from_slice(&clamp16(v).to_le_bytes());
                    }
                    let frames = (target - written_audio) as f64;
                    let s = crate::video::copy_sample(&bytes, written_audio as f64 / RATE as f64, frames / RATE as f64)?;
                    unsafe { writer.WriteSample(a, &s) }.map_err(werr)?;
                    written_audio = target;
                }
            }
        }
        unsafe {
            ReleaseDC(None, screen);
        }
        if last_video.is_none() {
            return Err(end_reason.unwrap_or_else(|| "The recording was too short to save.".into()));
        }
        unsafe { writer.Finalize() }.map_err(|e| format!("The recording could not be finished: {}", e.message()))?;
        if let Some(reason) = end_reason {
            crate::notify_later(reason);
        }
        Ok(())
    })();
    RECORDING.store(false, Ordering::SeqCst);
    if let Ok(mut c) = CLOCK.lock() {
        *c = None;
    }
    let outcome = match result {
        Ok(()) => std::fs::rename(&part, &path).map(|_| path.clone()).map_err(|e| format!("The recording could not be saved: {e}")),
        Err(e) => Err(e),
    };
    if outcome.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    // A failure before the first frame goes back to the caller of `start`, which reports it; after that the host is told.
    if started.load(Ordering::SeqCst) {
        post_done(host, outcome);
    } else if let Err(e) = outcome {
        let _ = ready.send(Err(e));
    }
}

/// Starts recording `area`. Returns once the first frame can be written, or with the reason it cannot.
pub fn start(host: HWND, area: Area, opts: Options, show_controls: bool) -> Result<(), String> {
    if RECORDING.swap(true, Ordering::SeqCst) {
        return Err("A recording is already running.".into());
    }
    let bounds = match area {
        Area::Region(r) | Area::Display(r) => Some(r),
        Area::Window(h) => window_bounds(HWND(h as *mut _)),
    };
    let Some(b) = bounds else {
        RECORDING.store(false, Ordering::SeqCst);
        return Err("That window cannot be recorded. Choose a region instead.".into());
    };
    let (w, h) = (even(b.right - b.left), even(b.bottom - b.top));
    if w < 16 || h < 16 {
        RECORDING.store(false, Ordering::SeqCst);
        return Err("That area is too small to record.".into());
    }
    STOP.store(false, Ordering::SeqCst);
    PAUSED.store(false, Ordering::SeqCst);
    MIC_ON.store(true, Ordering::SeqCst);
    SYS_ON.store(true, Ordering::SeqCst);
    let (tx, rx) = std::sync::mpsc::channel();
    let hostv = host.0 as isize;
    let spawned = std::thread::Builder::new().name("kelvra-capture-record".into()).spawn(move || worker(hostv, area, w, h, opts, tx));
    if spawned.is_err() {
        RECORDING.store(false, Ordering::SeqCst);
        return Err("The recording could not start.".into());
    }
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            stop();
            return Err("The recording did not start in time.".into());
        }
    }
    unsafe {
        let _ = PostMessageW(Some(host), WM_APP_RECORD_STATE, WPARAM(1), LPARAM(0));
    }
    if show_controls {
        let frame = match area {
            Area::Window(_) => None,
            Area::Region(_) | Area::Display(_) => Some(RECT { left: b.left, top: b.top, right: b.left + w as i32, bottom: b.top + h as i32 }),
        };
        open_controls(b, frame);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Control bar and frame.

#[derive(Clone, Copy, PartialEq, Debug)]
enum BarHit {
    Pause,
    Mic,
    Sys,
    Stop,
}

struct Bar {
    fonts: Fonts,
    hits: Hits<BarHit>,
}

thread_local! {
    static BAR_STATE: std::cell::RefCell<Option<Bar>> = const { std::cell::RefCell::new(None) };
}

const BAR_TIMER: usize = 1;

fn format_time(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// Lays out and paints the bar into `dc` at `w` x `h`. Returns the width it wants.
fn paint_bar(b: &mut Bar, dc: HDC, w: i32, h: i32) -> i32 {
    let f = &b.fonts;
    b.hits.clear();
    let area = ui::rect(0, 0, w, h);
    gdi::rounded(dc, area, gdi::BG_SIDEBAR, gdi::BORDER, f.px(12));
    let cy = h / 2;
    let mut x = f.px(14);
    let paused = PAUSED.load(Ordering::SeqCst);
    let d = f.px(10);
    let dot = if paused { gdi::STATUS_BLOCKED } else { gdi::STATUS_ERROR };
    gdi::rounded(dc, ui::rect(x, cy - d / 2, x + d, cy + d / 2), dot, dot, d);
    x += d + f.px(10);
    let label = if paused { "Paused" } else { "Recording" };
    let (lw, _) = gdi::measure(dc, label, f.body_b);
    gdi::text(dc, label, ui::rect(x, 0, x + lw + 2, h), gdi::TEXT, f.body_b, ui::LEFT);
    x += lw + f.px(10);
    let time = format_time(elapsed());
    let (tw, _) = gdi::measure(dc, "00:00:00", f.mono);
    gdi::text(dc, &time, ui::rect(x, 0, x + tw, h), gdi::TEXT_2, f.mono, ui::LEFT);
    x += tw + f.px(12);
    let by = (h - f.px(36)) / 2;
    x += ui::button(f, dc, &mut b.hits, x, by, if paused { "Resume" } else { "Pause" }, BarHit::Pause, Kind::Ghost, false) + f.px(4);
    if HAS_MIC.load(Ordering::SeqCst) {
        let on = MIC_ON.load(Ordering::SeqCst);
        x += ui::chip(f, dc, &mut b.hits, x, (h - f.px(30)) / 2, if on { "Mic on" } else { "Mic off" }, BarHit::Mic, on) + f.px(6);
    }
    if HAS_SYS.load(Ordering::SeqCst) {
        let on = SYS_ON.load(Ordering::SeqCst);
        x += ui::chip(f, dc, &mut b.hits, x, (h - f.px(30)) / 2, if on { "Sound on" } else { "Sound off" }, BarHit::Sys, on) + f.px(10);
    }
    x += ui::button(f, dc, &mut b.hits, x, by, "Stop", BarHit::Stop, Kind::Primary, false);
    x + f.px(10)
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut cr = RECT::default();
            let _ = GetClientRect(hwnd, &mut cr);
            if let Some(back) = Dib::new(cr.right, cr.bottom) {
                gdi::fill(back.dc, cr, gdi::BG_CANVAS);
                BAR_STATE.with(|s| {
                    if let Some(b) = s.borrow_mut().as_mut() {
                        paint_bar(b, back.dc, cr.right, cr.bottom);
                    }
                });
                let _ = BitBlt(dc, 0, 0, cr.right, cr.bottom, Some(back.dc), 0, 0, SRCCOPY);
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let p = ui::point(lp);
            BAR_STATE.with(|s| {
                if let Some(b) = s.borrow_mut().as_mut() {
                    let h = b.hits.at(p);
                    if h != b.hits.hover {
                        b.hits.hover = h;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let p = ui::point(lp);
            let hit = BAR_STATE.with(|s| s.borrow().as_ref().and_then(|b| b.hits.at(p)));
            match hit {
                Some(BarHit::Pause) => set_paused(!PAUSED.load(Ordering::SeqCst)),
                Some(BarHit::Mic) => MIC_ON.store(!MIC_ON.load(Ordering::SeqCst), Ordering::SeqCst),
                Some(BarHit::Sys) => SYS_ON.store(!SYS_ON.load(Ordering::SeqCst), Ordering::SeqCst),
                Some(BarHit::Stop) => stop(),
                None => {}
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            return LRESULT(0);
        }
        WM_TIMER => {
            if !is_recording() {
                close_controls();
            } else {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), BAR_TIMER);
            BAR_STATE.with(|s| s.borrow_mut().take());
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe extern "system" fn frame_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => {
            let mut cr = RECT::default();
            let _ = GetClientRect(hwnd, &mut cr);
            gdi::fill(HDC(wp.0 as *mut _), cr, gdi::ACCENT);
            return LRESULT(1);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn register(name: windows::core::PCWSTR, proc: WNDPROC) {
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: proc,
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: name,
            ..Default::default()
        };
        RegisterClassExW(&class);
    }
}

/// Where the bar goes: centred just above `area`, else just below it, else inside its top edge.
fn bar_position(area: RECT, screen: RECT, w: i32, h: i32, gap: i32) -> (i32, i32) {
    let cx = (area.left + area.right) / 2;
    let x = (cx - w / 2).clamp(screen.left, (screen.right - w).max(screen.left));
    let y = if area.top - gap - h >= screen.top {
        area.top - gap - h
    } else if area.bottom + gap + h <= screen.bottom {
        area.bottom + gap
    } else {
        area.top + gap
    };
    (x, y)
}

fn open_controls(area: RECT, frame: Option<RECT>) {
    close_controls();
    register(w!("KelvraCaptureRecordBar"), Some(bar_proc));
    register(w!("KelvraCaptureRecordFrame"), Some(frame_proc));
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let center = POINT { x: (area.left + area.right) / 2, y: (area.top + area.bottom) / 2 };
        let mon = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let scale = {
            let mut dx = 0u32;
            let mut dy = 0u32;
            if windows::Win32::UI::HiDpi::GetDpiForMonitor(mon, windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
                dx as f64 / 96.0
            } else {
                1.0
            }
        };
        let fonts = Fonts::new(scale);
        let h = fonts.px(52);
        // Measure the bar once off screen.
        let want = Dib::new(fonts.px(900), h)
            .map(|d| {
                let mut b = Bar { fonts: Fonts::new(scale), hits: Hits::default() };
                paint_bar(&mut b, d.dc, fonts.px(900), h)
            })
            .unwrap_or(fonts.px(520));
        let (x, y) = bar_position(area, mi.rcMonitor, want, h, fonts.px(10));
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        if let Ok(bar) = CreateWindowExW(ex, w!("KelvraCaptureRecordBar"), w!("KELVRA Capture recording"), WS_POPUP, x, y, want, h, None, None, Some(instance.into()), None) {
            let _ = SetWindowDisplayAffinity(bar, WDA_EXCLUDEFROMCAPTURE);
            let rgn = CreateRoundRectRgn(0, 0, want + 1, h + 1, fonts.px(12), fonts.px(12));
            let _ = SetWindowRgn(bar, Some(rgn), false);
            BAR_STATE.with(|s| *s.borrow_mut() = Some(Bar { fonts, hits: Hits::default() }));
            SetTimer(Some(bar), BAR_TIMER, 250, None);
            let _ = ShowWindow(bar, SW_SHOWNOACTIVATE);
            BAR.store(bar.0 as isize, Ordering::SeqCst);
        }
        if let Some(r) = frame {
            let t = (2.0 * scale).round().max(2.0) as i32;
            let outer = RECT { left: r.left - t, top: r.top - t, right: r.right + t, bottom: r.bottom + t };
            let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED;
            if let Ok(fw) = CreateWindowExW(ex, w!("KelvraCaptureRecordFrame"), w!(""), WS_POPUP, outer.left, outer.top, outer.right - outer.left, outer.bottom - outer.top, None, None, Some(instance.into()), None) {
                let _ = SetLayeredWindowAttributes(fw, windows::Win32::Foundation::COLORREF(0), 255, LWA_ALPHA);
                let _ = SetWindowDisplayAffinity(fw, WDA_EXCLUDEFROMCAPTURE);
                let ow = outer.right - outer.left;
                let oh = outer.bottom - outer.top;
                let ring = CreateRectRgn(0, 0, ow, oh);
                let hole = CreateRectRgn(t, t, ow - t, oh - t);
                CombineRgn(Some(ring), Some(ring), Some(hole), RGN_DIFF);
                let _ = DeleteObject(HGDIOBJ(hole.0));
                let _ = SetWindowRgn(fw, Some(ring), false);
                let _ = ShowWindow(fw, SW_SHOWNOACTIVATE);
                FRAME.store(fw.0 as isize, Ordering::SeqCst);
            }
        }
    }
}

/// Closes the control bar and frame, if open.
pub fn close_controls() {
    for slot in [&BAR, &FRAME] {
        let raw = slot.swap(0, Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                let _ = DestroyWindow(HWND(raw as *mut _));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Area picker: a frozen, dimmed copy of the screen.

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Region,
    Window,
    Display,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum PickHit {
    Mode(Mode),
    Mic,
    Sys,
    Cancel,
}

struct Picker {
    host: isize,
    opts: Options,
    origin: POINT,
    bright: Dib,
    dim: Dib,
    mode: Mode,
    anchor: Option<POINT>,
    cursor: POINT,
    windows: Vec<(isize, RECT)>,
    monitors: Vec<RECT>,
    fonts: Fonts,
    hits: Hits<PickHit>,
}

thread_local! {
    static PICKER: std::cell::RefCell<Option<(HWND, Picker)>> = const { std::cell::RefCell::new(None) };
}

fn normalize(a: POINT, b: POINT) -> RECT {
    RECT { left: a.x.min(b.x), top: a.y.min(b.y), right: a.x.max(b.x), bottom: a.y.max(b.y) }
}

/// The selection under the pointer, in picker (client) pixels.
fn pick_rect(p: &Picker) -> Option<RECT> {
    match p.mode {
        Mode::Region => p.anchor.map(|a| normalize(a, p.cursor)),
        Mode::Window => p.windows.iter().find(|(_, r)| ui::inside(r, p.cursor)).map(|(_, r)| *r),
        Mode::Display => p.monitors.iter().find(|r| ui::inside(r, p.cursor)).copied(),
    }
}

fn paint_picker(p: &mut Picker, dc: HDC, w: i32, h: i32) {
    unsafe {
        let _ = BitBlt(dc, 0, 0, w, h, Some(p.dim.dc), 0, 0, SRCCOPY);
    }
    if let Some(r) = pick_rect(p) {
        unsafe {
            let _ = BitBlt(dc, r.left, r.top, r.right - r.left, r.bottom - r.top, Some(p.bright.dc), r.left, r.top, SRCCOPY);
        }
        let t = p.fonts.px(2).max(2);
        gdi::outline(dc, RECT { left: r.left - t, top: r.top - t, right: r.right + t, bottom: r.bottom + t }, gdi::ACCENT, t);
        let label = format!("{} x {}", even(r.right - r.left), even(r.bottom - r.top));
        let f = &p.fonts;
        let (lw, _) = gdi::measure(dc, &label, f.mono);
        let ly = if r.bottom + f.px(34) < h { r.bottom + f.px(8) } else { r.top + f.px(8) };
        let lr = ui::rect(r.left, ly, r.left + lw + f.px(16), ly + f.px(24));
        gdi::rounded(dc, lr, gdi::BG_PANEL, gdi::BG_PANEL, f.px(6));
        gdi::text(dc, &label, lr, gdi::TEXT, f.mono, ui::CENTER);
    }
    // Toolbar on the monitor under the pointer, top centre.
    let mon = p.monitors.iter().find(|r| ui::inside(r, p.cursor)).or(p.monitors.first()).copied().unwrap_or(ui::rect(0, 0, w, h));
    let f = &p.fonts;
    p.hits.clear();
    let bh = f.px(52);
    let probe = {
        let mut x = f.px(14);
        for l in ["Region", "Window", "Full screen", "Mic", "System sound"] {
            x += gdi::measure(dc, l, f.small_b).0 + f.px(24) + f.px(6);
        }
        x + ui::button_width(f, dc, "Cancel", Kind::Ghost) + f.px(24) + gdi::measure(dc, "Record", f.body_b).0
    };
    let bw = probe + f.px(16);
    let bx = (mon.left + mon.right) / 2 - bw / 2;
    let by = mon.top + f.px(16);
    let bar = ui::rect(bx, by, bx + bw, by + bh);
    gdi::rounded(dc, bar, gdi::BG_SIDEBAR, gdi::BORDER, f.px(12));
    let cy = by + (bh - f.px(30)) / 2;
    let mut x = bx + f.px(14);
    gdi::text(dc, "Record", ui::rect(x, by, x + f.px(80), by + bh), gdi::TEXT, f.body_b, ui::LEFT);
    x += gdi::measure(dc, "Record", f.body_b).0 + f.px(16);
    for (m, l) in [(Mode::Region, "Region"), (Mode::Window, "Window"), (Mode::Display, "Full screen")] {
        x += ui::chip(f, dc, &mut p.hits, x, cy, l, PickHit::Mode(m), p.mode == m) + f.px(6);
    }
    x += f.px(8);
    x += ui::chip(f, dc, &mut p.hits, x, cy, "Mic", PickHit::Mic, p.opts.mic) + f.px(6);
    x += ui::chip(f, dc, &mut p.hits, x, cy, "System sound", PickHit::Sys, p.opts.system_audio) + f.px(6);
    ui::button(f, dc, &mut p.hits, x, by + (bh - f.px(36)) / 2, "Cancel", PickHit::Cancel, Kind::Ghost, false);
    let hint = match p.mode {
        Mode::Region => "Drag across the area to record",
        Mode::Window => "Click the window to record",
        Mode::Display => "Click the screen to record",
    };
    let hr = ui::rect(bar.left, bar.bottom + f.px(8), bar.right, bar.bottom + f.px(30));
    gdi::text(dc, hint, hr, gdi::TEXT, f.small, ui::CENTER);
}

fn finish_pick(area: Option<Area>) {
    let taken = PICKER.with(|s| s.borrow_mut().take());
    let Some((hwnd, p)) = taken else { return };
    unsafe {
        let _ = ReleaseCapture();
        let _ = DestroyWindow(hwnd);
    }
    let Some(area) = area else {
        // Cancelled: bring back the main window if it stepped aside.
        crate::library::capture_finished();
        return;
    };
    // Let the picker disappear from the screen before the first frame.
    unsafe {
        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
    }
    std::thread::sleep(Duration::from_millis(120));
    if let Err(e) = start(HWND(p.host as *mut _), area, p.opts.clone(), true) {
        crate::notify("The recording did not start", &e);
        crate::library::capture_finished();
    }
}

fn to_screen(p: &Picker, r: RECT) -> RECT {
    RECT { left: r.left + p.origin.x, top: r.top + p.origin.y, right: r.right + p.origin.x, bottom: r.bottom + p.origin.y }
}

unsafe extern "system" fn picker_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut cr = RECT::default();
            let _ = GetClientRect(hwnd, &mut cr);
            if let Some(back) = Dib::new(cr.right, cr.bottom) {
                PICKER.with(|s| {
                    if let Some((_, p)) = s.borrow_mut().as_mut() {
                        paint_picker(p, back.dc, cr.right, cr.bottom);
                    }
                });
                let _ = BitBlt(dc, 0, 0, cr.right, cr.bottom, Some(back.dc), 0, 0, SRCCOPY);
            }
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let pt = ui::point(lp);
            PICKER.with(|s| {
                if let Some((_, p)) = s.borrow_mut().as_mut() {
                    p.cursor = pt;
                    p.hits.hover = p.hits.at(pt);
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let pt = ui::point(lp);
            enum Next {
                Nothing,
                Done(Option<Area>),
            }
            let next = PICKER.with(|s| {
                let mut b = s.borrow_mut();
                let Some((_, p)) = b.as_mut() else { return Next::Nothing };
                p.cursor = pt;
                match p.hits.at(pt) {
                    Some(PickHit::Mode(m)) => {
                        p.mode = m;
                        p.anchor = None;
                        Next::Nothing
                    }
                    Some(PickHit::Mic) => {
                        p.opts.mic = !p.opts.mic;
                        Next::Nothing
                    }
                    Some(PickHit::Sys) => {
                        p.opts.system_audio = !p.opts.system_audio;
                        Next::Nothing
                    }
                    Some(PickHit::Cancel) => Next::Done(None),
                    None => match p.mode {
                        Mode::Region => {
                            p.anchor = Some(pt);
                            let _ = SetCapture(hwnd);
                            Next::Nothing
                        }
                        Mode::Window => match p.windows.iter().find(|(_, r)| ui::inside(r, pt)) {
                            Some((h, _)) => Next::Done(Some(Area::Window(*h))),
                            None => Next::Nothing,
                        },
                        Mode::Display => match p.monitors.iter().find(|r| ui::inside(r, pt)) {
                            Some(r) => Next::Done(Some(Area::Display(to_screen(p, *r)))),
                            None => Next::Nothing,
                        },
                    },
                }
            });
            match next {
                Next::Done(a) => finish_pick(a),
                Next::Nothing => {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let pt = ui::point(lp);
            let area = PICKER.with(|s| {
                let mut b = s.borrow_mut();
                let (_, p) = b.as_mut()?;
                let a = p.anchor.take()?;
                let r = normalize(a, pt);
                (r.right - r.left >= 16 && r.bottom - r.top >= 16).then(|| Area::Region(to_screen(p, r)))
            });
            let _ = ReleaseCapture();
            if area.is_some() {
                finish_pick(area);
            } else {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            finish_pick(None);
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wp.0 as u16;
            if vk == VK_ESCAPE.0 {
                finish_pick(None);
            } else if vk == VK_RETURN.0 {
                // Enter records the screen under the pointer.
                let area = PICKER.with(|s| {
                    let b = s.borrow();
                    let (_, p) = b.as_ref()?;
                    p.monitors.iter().find(|r| ui::inside(r, p.cursor)).map(|r| Area::Display(to_screen(p, *r)))
                });
                if area.is_some() {
                    finish_pick(area);
                }
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn dimmed(bgra: &[u8]) -> Vec<u8> {
    bgra.chunks_exact(4).flat_map(|p| [(p[0] as u16 * 40 / 100) as u8, (p[1] as u16 * 40 / 100) as u8, (p[2] as u16 * 40 / 100) as u8, 255]).collect()
}

/// Shows the area picker; recording starts when an area is chosen. Esc cancels.
pub fn choose_and_start(host: HWND, opts: Options) {
    if is_recording() {
        stop();
        return;
    }
    if PICKER.with(|s| s.borrow().is_some()) {
        return;
    }
    let frame = match crate::screen::capture() {
        Ok(f) => f,
        Err(e) => return crate::notify("KELVRA Capture", &e),
    };
    let (w, h) = (frame.width as i32, frame.height as i32);
    let (Some(bright), Some(dim)) = (Dib::from_bgra(&frame.bgra, w, h), Dib::from_bgra(&dimmed(&frame.bgra), w, h)) else {
        return crate::notify("KELVRA Capture", "Not enough memory to show the screen.");
    };
    let origin = POINT { x: frame.x, y: frame.y };
    let shift = |r: RECT| RECT { left: r.left - origin.x, top: r.top - origin.y, right: r.right - origin.x, bottom: r.bottom - origin.y };
    let windows = crate::screen::windows_in_z_order().into_iter().map(|(h, r)| (h, shift(r))).collect();
    let monitors: Vec<RECT> = crate::screen::monitors().into_iter().map(shift).collect();
    register(w!("KelvraCaptureRecordPicker"), Some(picker_proc));
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let Ok(hwnd) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, w!("KelvraCaptureRecordPicker"), w!("KELVRA Capture"), WS_POPUP, frame.x, frame.y, w, h, None, None, Some(instance.into()), None) else {
            return crate::notify("KELVRA Capture", "The recording picker could not open.");
        };
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let scale = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f64 / 96.0;
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let cursor = POINT { x: cursor.x - origin.x, y: cursor.y - origin.y };
        let picker = Picker {
            host: host.0 as isize,
            opts,
            origin,
            bright,
            dim,
            mode: Mode::Region,
            anchor: None,
            cursor,
            windows,
            monitors,
            fonts: Fonts::new(if scale > 0.0 { scale } else { 1.0 }),
            hits: Hits::default(),
        };
        PICKER.with(|s| *s.borrow_mut() = Some((hwnd, picker)));
        let _ = SetCursor(Some(LoadCursorW(None, IDC_CROSS).unwrap_or_default()));
        let _ = ShowWindow(hwnd, SW_SHOW);
        crate::hook::nudge_foreground();
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
}

/// Renders the control bar off screen (for layout checks).
#[cfg(test)]
fn render_bar(scale: f64) -> Vec<u8> {
    let f = Fonts::new(scale);
    let (w, h) = (f.px(620), f.px(52));
    let d = Dib::new(w, h).unwrap();
    gdi::fill(d.dc, ui::rect(0, 0, w, h), gdi::BG_CANVAS);
    let mut b = Bar { fonts: f, hits: Hits::default() };
    paint_bar(&mut b, d.dc, w, h);
    unsafe { std::slice::from_raw_parts(d.bits, (w * h * 4) as usize) }.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_even_for_h264() {
        assert_eq!(even(1921), 1920);
        assert_eq!(even(1080), 1080);
        assert_eq!(even(1), 2);
    }

    #[test]
    fn the_clock_leaves_pauses_out() {
        let t0 = Instant::now();
        let mut c = Clock::new(t0);
        c.pause(t0 + Duration::from_secs(2));
        assert_eq!(c.active(t0 + Duration::from_secs(5)), Duration::from_secs(2));
        c.resume(t0 + Duration::from_secs(5));
        assert_eq!(c.active(t0 + Duration::from_secs(6)), Duration::from_secs(3));
    }

    #[test]
    fn sound_lags_the_clock_and_mixes_without_wrapping() {
        assert_eq!(audio_target(0.1), 0);
        assert_eq!(audio_target(1.15), 48_000);
        let mut a = vec![30_000i32, -30_000];
        mix_into(&mut a, &[10_000, -10_000]);
        assert_eq!((clamp16(a[0]), clamp16(a[1])), (i16::MAX, i16::MIN));
    }

    #[test]
    fn names_never_collide() {
        assert_eq!(recording_name("s", |_| false), "KELVRA Recording s.mp4");
        assert_eq!(recording_name("s", |n| n == "KELVRA Recording s.mp4"), "KELVRA Recording s (2).mp4");
    }

    #[test]
    fn the_bar_sits_above_the_area_when_it_fits() {
        let screen = ui::rect(0, 0, 1920, 1080);
        assert_eq!(bar_position(ui::rect(400, 300, 1400, 900), screen, 600, 52, 10), (600, 238));
        // Full screen: no room above or below, so inside the top edge.
        assert_eq!(bar_position(screen, screen, 600, 52, 10), (660, 10));
        assert_eq!(format_time(Duration::from_secs(65)), "01:05");
    }

    #[test]
    fn the_control_bar_renders() {
        let px = render_bar(1.5);
        assert!(px.chunks_exact(4).any(|p| p[2] > 0xC0 && p[1] < 0x90 && p[0] < 0x70), "the coral Stop button is drawn");
        if let Some(dir) = std::env::var_os("KC_RENDER_DIR") {
            let f = Fonts::new(1.5);
            let png = crate::save::encode_png(&px, f.px(620) as u32, f.px(52) as u32).unwrap();
            std::fs::write(std::path::Path::new(&dir).join("record-bar.png"), png).unwrap();
        }
    }
}
