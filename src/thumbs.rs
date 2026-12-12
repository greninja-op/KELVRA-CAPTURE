//! The capture stack: bare screenshots on the left or right screen edge, newest at the bottom. No frame, title or
//! buttons: the window is shaped to the images, so the gaps between them are not part of it.
//!
//! The stack is excluded from screen capture, so a new screenshot never contains older ones.
//!
//! - Click selects a capture. Ctrl+click adds or removes one. Shift+click selects a range. Ctrl+A selects all.
//! - Ctrl+C copies the selection: one capture as an image, several as files. Copied captures leave the stack.
//! - Drag a capture out: the PNG goes to the drop target as a real file (browser upload, editor, chat).
//!   Dragging a selected capture drags the whole selection.
//! - Pointing at a capture shows a close button in its corner; click it to close that capture.
//! - Double-click opens the file. Right-click: Open, Copy Image, Copy File, Copy Path, Show in Folder, Remove, Delete.
//! - Esc clears the selection, or hides the stack when nothing is selected.
//! - Each capture leaves the stack on its own after the time set in the tray menu (10 seconds by default). Pointing
//!   at the stack, dragging, an open menu or a selection pauses that.
//! - Leaving the stack never deletes a file. Only Delete removes the file from disk, after a prompt.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL, VK_ESCAPE, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gdi::{self, Dib};
use crate::{save, share};

const MAX_CARDS: usize = 6;
const THUMB_W: i32 = 220;
const THUMB_H: i32 = 124;

struct Card {
    path: PathBuf,
    thumb: Dib,
    selected: bool,
    /// When the countdown to leaving the stack last restarted.
    seen: Instant,
}

/// Seconds a capture stays on the stack; 0 means until copied or removed.
static HIDE_AFTER: AtomicU32 = AtomicU32::new(10);
/// Set while a menu or a drag is running, so captures do not leave under the pointer.
static BUSY: AtomicBool = AtomicBool::new(false);
const TIMER_ID: usize = 1;

pub fn set_hide_after(seconds: u32) {
    HIDE_AFTER.store(seconds, Ordering::Relaxed);
}

/// Which captures have been on the stack long enough to leave. Selected ones stay. Pure, for tests.
fn expired(cards: &[(bool, Instant)], now: Instant, after: Duration) -> Vec<bool> {
    cards.iter().map(|(selected, seen)| !*selected && now.duration_since(*seen) >= after).collect()
}

/// Runs twice a second while the stack is open.
fn tick() {
    let secs = HIDE_AFTER.load(Ordering::Relaxed);
    STATE.with(|s| {
        let mut b = s.borrow_mut();
        let Some(st) = b.as_mut() else { return };
        if st.cards.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut cursor = POINT::default();
        let mut rect = RECT::default();
        let hovered = unsafe { GetCursorPos(&mut cursor).is_ok() && GetWindowRect(st.hwnd, &mut rect).is_ok() } && contains(&rect, cursor);
        if hovered || st.press.is_some() || BUSY.load(Ordering::Relaxed) || secs == 0 {
            for c in &mut st.cards {
                c.seen = now;
            }
            return;
        }
        let gone = expired(&st.cards.iter().map(|c| (c.selected, c.seen)).collect::<Vec<_>>(), now, Duration::from_secs(secs as u64));
        if gone.iter().any(|g| *g) {
            let mut i = 0;
            st.cards.retain(|_| {
                let keep = !gone[i];
                i += 1;
                keep
            });
            st.anchor = None;
            place(st);
        }
    });
}

struct State {
    hwnd: HWND,
    /// Oldest first; drawn top to bottom, so the newest capture sits nearest the taskbar.
    cards: Vec<Card>,
    right_edge: bool,
    press: Option<(usize, POINT)>,
    /// The last plainly clicked card, the start of a Shift+click range.
    anchor: Option<usize>,
    /// The capture under the pointer, which shows its close button.
    hover: Option<usize>,
    tracking: bool,
    scale: f64,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

const ID_OPEN: usize = 1;
const ID_COPY_IMAGE: usize = 2;
const ID_COPY_FILE: usize = 3;
const ID_COPY_PATH: usize = 4;
const ID_SHOW: usize = 5;
const ID_REMOVE: usize = 6;
const ID_DELETE: usize = 7;
const ID_HIDE_ALL: usize = 8;
const ID_SELECT_ALL: usize = 9;

fn px(st: &State, v: i32) -> i32 {
    (v as f64 * st.scale).round() as i32
}

/// Each card's rectangle in window pixels. Images keep their own width and line up on the screen edge.
fn layout(st: &State) -> (i32, i32, Vec<RECT>) {
    let gap = px(st, 8);
    let width = st.cards.iter().map(|c| c.thumb.width).max().unwrap_or(1);
    let mut y = 0;
    let mut rects = Vec::with_capacity(st.cards.len());
    for c in &st.cards {
        let left = if st.right_edge { width - c.thumb.width } else { 0 };
        rects.push(RECT { left, top: y, right: left + c.thumb.width, bottom: y + c.thumb.height });
        y += c.thumb.height + gap;
    }
    (width, (y - gap).max(1), rects)
}

/// The close button in the top right corner of a capture.
fn close_rect(st: &State, card: &RECT) -> RECT {
    let (size, inset) = (px(st, 22), px(st, 6));
    RECT { left: card.right - inset - size, top: card.top + inset, right: card.right - inset, bottom: card.top + inset + size }
}

fn contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

fn place(st: &State) {
    if st.cards.is_empty() {
        unsafe {
            let _ = ShowWindow(st.hwnd, SW_HIDE);
        }
        return;
    }
    let (width, height, rects) = layout(st);
    let mut cursor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor);
    }
    let work = crate::screen::work_area_near(cursor);
    let margin = px(st, 12);
    let x = if st.right_edge { work.right - width - margin } else { work.left + margin };
    let y = (work.bottom - height - margin).max(work.top + margin);
    unsafe {
        // The window is exactly the images: a region made of their rounded rectangles.
        let radius = px(st, 8);
        let region = CreateRectRgn(0, 0, 0, 0);
        for r in &rects {
            let card = CreateRoundRectRgn(r.left, r.top, r.right + 1, r.bottom + 1, radius, radius);
            CombineRgn(Some(region), Some(region), Some(card), RGN_OR);
            let _ = DeleteObject(HGDIOBJ(card.0));
        }
        let _ = SetWindowRgn(st.hwnd, Some(region), false);
        let _ = SetWindowPos(st.hwnd, Some(HWND_TOPMOST), x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(Some(st.hwnd), None, false);
    }
}

fn ensure_window(right_edge: bool) -> Result<(), String> {
    let exists = STATE.with(|s| s.borrow().is_some());
    if exists {
        STATE.with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                st.right_edge = right_edge;
            }
        });
        return Ok(());
    }
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            lpszClassName: w!("KelvraCaptureStack"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("KelvraCaptureStack"),
            w!("KELVRA Capture"),
            WS_POPUP,
            0,
            0,
            10,
            10,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("The capture stack could not open: {e}"))?;
        // Keeps the stack out of every capture, ours included, so new screenshots never contain older ones.
        // Needs Windows 10 2004 or later; on older systems the stack is hidden while the screen is frozen.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        SetTimer(Some(hwnd), TIMER_ID, 500, None);
        let scale = GetDpiForWindow(hwnd) as f64 / 96.0;
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                hwnd,
                cards: Vec::new(),
                right_edge,
                press: None,
                anchor: None,
                hover: None,
                tracking: false,
                scale: if scale > 0.0 { scale } else { 1.0 },
            })
        });
    }
    Ok(())
}

/// Hides the stack before the screen is frozen, for Windows versions that cannot exclude it from capture. Returns
/// whether it was visible, so the caller can show it again.
pub fn hide_for_capture() -> bool {
    STATE.with(|s| {
        let b = s.borrow();
        let Some(st) = b.as_ref() else { return false };
        let mut affinity = 0u32;
        let excluded = unsafe { GetWindowDisplayAffinity(st.hwnd, &mut affinity) }.is_ok() && affinity == WDA_EXCLUDEFROMCAPTURE.0;
        let visible = unsafe { IsWindowVisible(st.hwnd) }.as_bool();
        if visible && !excluded {
            unsafe {
                let _ = ShowWindow(st.hwnd, SW_HIDE);
            }
            return true;
        }
        false
    })
}

pub fn show_after_capture() {
    STATE.with(|s| {
        if let Some(st) = s.borrow().as_ref() {
            place(st);
        }
    });
}

/// Adds a new capture at the bottom of the stack and shows the stack without taking focus.
pub fn push(path: PathBuf, bgra: &[u8], width: u32, height: u32, right_edge: bool) -> Result<(), String> {
    ensure_window(right_edge)?;
    STATE.with(|s| {
        let mut b = s.borrow_mut();
        let st = b.as_mut().ok_or("The capture stack is not open.")?;
        let (tw, th) = (px(st, THUMB_W) as u32, px(st, THUMB_H) as u32);
        let (small, sw, sh) = save::thumbnail(bgra, width, height, tw, th);
        let thumb = Dib::from_bgra(&small, sw as i32, sh as i32).ok_or("Not enough memory for the preview.")?;
        st.cards.push(Card { path, thumb, selected: false, seen: Instant::now() });
        if st.cards.len() > MAX_CARDS {
            let extra = st.cards.len() - MAX_CARDS;
            st.cards.drain(..extra);
        }
        st.anchor = None;
        place(st);
        Ok(())
    })
}

/// Shows the stack again, filled with the newest files from the captures folder when it is empty.
pub fn reopen(right_edge: bool, folder: &std::path::Path) -> Result<(), String> {
    ensure_window(right_edge)?;
    let empty = STATE.with(|s| s.borrow().as_ref().map(|st| st.cards.is_empty()).unwrap_or(true));
    if empty {
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(folder)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("png")).unwrap_or(false))
                    .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        let newest: Vec<PathBuf> = files.into_iter().rev().take(MAX_CARDS).map(|(_, p)| p).collect();
        for path in newest.into_iter().rev() {
            if let Ok((bgra, w, h, _)) = share::read_bgra(&path) {
                push(path, &bgra, w, h, right_edge)?;
            }
        }
    }
    STATE.with(|s| {
        let b = s.borrow();
        match b.as_ref() {
            Some(st) if !st.cards.is_empty() => {
                place(st);
                Ok(())
            }
            _ => Err("No captures yet. Press PrtScn to take one.".to_string()),
        }
    })
}

fn paint(st: &State, dc: HDC) {
    let (width, height, rects) = layout(st);
    let Some(back) = Dib::new(width, height) else { return };
    let b = back.dc;
    for (c, r) in st.cards.iter().zip(&rects) {
        unsafe {
            let _ = BitBlt(b, r.left, r.top, c.thumb.width, c.thumb.height, Some(c.thumb.dc), 0, 0, SRCCOPY);
        }
        // Selection is the one mark drawn on an image: an accent edge just inside it.
        if c.selected {
            gdi::outline(b, *r, gdi::ACCENT, px(st, 3).max(2));
        }
    }
    if let Some(r) = st.hover.and_then(|i| rects.get(i)) {
        let close = close_rect(st, r);
        gdi::rounded(b, close, gdi::BG_PANEL, gdi::BORDER, px(st, 6));
        unsafe {
            let pen = CreatePen(PS_SOLID, px(st, 1).max(1), gdi::TEXT);
            let old = SelectObject(b, HGDIOBJ(pen.0));
            let inset = px(st, 7);
            let _ = MoveToEx(b, close.left + inset, close.top + inset, None);
            let _ = LineTo(b, close.right - inset, close.bottom - inset);
            let _ = MoveToEx(b, close.right - inset - 1, close.top + inset, None);
            let _ = LineTo(b, close.left + inset - 1, close.bottom - inset);
            SelectObject(b, old);
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    }
    unsafe {
        let _ = BitBlt(dc, 0, 0, width, height, Some(b), 0, 0, SRCCOPY);
    }
}

fn point(lp: LPARAM) -> POINT {
    POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 }
}

fn card_at(st: &State, p: POINT) -> Option<usize> {
    layout(st).2.iter().position(|r| contains(r, p))
}

/// The captures an action applies to: the selection when the clicked capture is part of it, else that capture.
fn targets(st: &State, index: usize) -> Vec<PathBuf> {
    if st.cards.get(index).map(|c| c.selected).unwrap_or(false) {
        st.cards.iter().filter(|c| c.selected).map(|c| c.path.clone()).collect()
    } else {
        st.cards.get(index).map(|c| vec![c.path.clone()]).unwrap_or_default()
    }
}

fn selected_paths() -> Vec<PathBuf> {
    STATE.with(|s| s.borrow().as_ref().map(|st| st.cards.iter().filter(|c| c.selected).map(|c| c.path.clone()).collect()).unwrap_or_default())
}

/// Takes these captures off the stack. The files stay on disk.
fn remove_paths(paths: &[PathBuf]) {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.cards.retain(|c| !paths.contains(&c.path));
            st.anchor = None;
            place(st);
        }
    });
}

fn hide() {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            st.cards.clear();
            st.anchor = None;
            unsafe {
                let _ = ShowWindow(st.hwnd, SW_HIDE);
            }
        }
    });
}

fn redraw() {
    STATE.with(|s| {
        if let Some(st) = s.borrow().as_ref() {
            unsafe {
                let _ = InvalidateRect(Some(st.hwnd), None, false);
            }
        }
    });
}

/// Copies captures to the clipboard: one as an image (also as PNG), several as files. On success they leave the stack.
fn copy(owner: HWND, paths: &[PathBuf]) -> Result<String, String> {
    match paths {
        [] => Err("Select a capture first.".into()),
        [one] => {
            let (px, w, h, png) = share::read_bgra(one)?;
            share::copy_image(owner, &px, w, h, Some(&png))?;
            remove_paths(paths);
            Ok("Image copied. Paste it with Ctrl+V.".into())
        }
        many => {
            share::copy_files(many)?;
            remove_paths(paths);
            Ok(format!("{} captures copied as files. Paste them into an upload box, chat or folder.", many.len()))
        }
    }
}

fn menu(hwnd: HWND, index: usize, at: POINT) {
    let paths = STATE.with(|s| s.borrow().as_ref().map(|st| targets(st, index)).unwrap_or_default());
    if paths.is_empty() {
        return;
    }
    let count = paths.len();
    let several = count > 1;
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let single = if several { MF_GRAYED } else { MF_STRING };
        let _ = AppendMenuW(m, single, ID_OPEN, w!("Open"));
        let _ = AppendMenuW(m, single, ID_COPY_IMAGE, w!("Copy Image\tCtrl+C"));
        let copy_file = if several { HSTRING::from(format!("Copy {count} Files\tCtrl+C")) } else { HSTRING::from("Copy File") };
        let _ = AppendMenuW(m, MF_STRING, ID_COPY_FILE, &copy_file);
        let copy_path = if several { HSTRING::from(format!("Copy {count} Paths")) } else { HSTRING::from("Copy Path") };
        let _ = AppendMenuW(m, MF_STRING, ID_COPY_PATH, &copy_path);
        let _ = AppendMenuW(m, single, ID_SHOW, w!("Show in Folder"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, ID_SELECT_ALL, w!("Select all\tCtrl+A"));
        let _ = AppendMenuW(m, MF_STRING, ID_REMOVE, w!("Remove from stack"));
        let _ = AppendMenuW(m, single, ID_DELETE, w!("Delete file..."));
        let _ = AppendMenuW(m, MF_STRING, ID_HIDE_ALL, w!("Hide stack\tEsc"));
        BUSY.store(true, Ordering::Relaxed);
        let chosen = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, at.x, at.y, None, hwnd, None);
        BUSY.store(false, Ordering::Relaxed);
        let _ = DestroyMenu(m);
        let result: Result<Option<String>, String> = match chosen.0 as usize {
            ID_OPEN => {
                share::open(&paths[0]);
                Ok(None)
            }
            ID_COPY_IMAGE => copy(hwnd, &paths[..1]).map(Some),
            ID_COPY_FILE => share::copy_files(&paths).map(|_| {
                remove_paths(&paths);
                Some(if several { format!("{count} files copied.") } else { "File copied.".into() })
            }),
            ID_COPY_PATH => {
                let text = paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\r\n");
                share::copy_text(hwnd, &text).map(|_| {
                    remove_paths(&paths);
                    Some(if several { format!("{count} paths copied.") } else { "Path copied.".into() })
                })
            }
            ID_SHOW => share::show_in_folder(&paths[0]).map(|_| None),
            ID_SELECT_ALL => {
                select_all();
                Ok(None)
            }
            ID_REMOVE => {
                remove_paths(&paths);
                Ok(None)
            }
            ID_DELETE => {
                let ask = HSTRING::from(format!("Delete {}?\n\nThe file is removed from disk. This cannot be undone.", paths[0].display()));
                if MessageBoxW(Some(hwnd), &ask, w!("KELVRA Capture"), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) == IDYES {
                    match std::fs::remove_file(&paths[0]) {
                        Ok(()) => {
                            remove_paths(&paths[..1]);
                            Ok(None)
                        }
                        Err(e) => Err(format!("The file could not be deleted: {e}")),
                    }
                } else {
                    Ok(None)
                }
            }
            ID_HIDE_ALL => {
                hide();
                Ok(None)
            }
            _ => Ok(None),
        };
        match result {
            Ok(Some(msg)) => crate::notify("KELVRA Capture", &msg),
            Ok(None) => {}
            Err(e) => crate::notify("KELVRA Capture", &e),
        }
    }
}

fn select_all() {
    STATE.with(|s| {
        if let Some(st) = s.borrow_mut().as_mut() {
            for c in &mut st.cards {
                c.selected = true;
            }
        }
    });
    redraw();
}

/// Applies a click to the selection. `ctrl` toggles one capture, `shift` selects from the anchor to it.
fn click_select(index: usize, ctrl: bool, shift: bool) {
    STATE.with(|s| {
        let mut b = s.borrow_mut();
        let Some(st) = b.as_mut() else { return };
        apply_click(&mut st.cards.iter_mut().map(|c| &mut c.selected).collect::<Vec<_>>(), &mut st.anchor, index, ctrl, shift);
    });
    redraw();
}

/// Selection rules, kept apart from the window for testing.
fn apply_click(selected: &mut [&mut bool], anchor: &mut Option<usize>, index: usize, ctrl: bool, shift: bool) {
    if index >= selected.len() {
        return;
    }
    if shift {
        let from = anchor.unwrap_or(index);
        let (lo, hi) = (from.min(index), from.max(index));
        for (i, s) in selected.iter_mut().enumerate() {
            **s = (lo..=hi).contains(&i) || (ctrl && **s);
        }
    } else if ctrl {
        *selected[index] = !*selected[index];
        *anchor = Some(index);
    } else {
        for (i, s) in selected.iter_mut().enumerate() {
            **s = i == index;
        }
        *anchor = Some(index);
    }
}

fn key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // A click activates the stack so Ctrl+C and Ctrl+A reach it. New captures appear without taking focus.
        WM_MOUSEACTIVATE => return LRESULT(MA_ACTIVATE as isize),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            STATE.with(|s| {
                if let Some(st) = s.borrow().as_ref() {
                    paint(st, dc);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let p = point(lp);
            let close = STATE.with(|s| {
                let b = s.borrow();
                let st = b.as_ref()?;
                let (_, _, rects) = layout(st);
                let i = card_at(st, p)?;
                contains(&close_rect(st, &rects[i]), p).then(|| st.cards[i].path.clone())
            });
            if let Some(path) = close {
                remove_paths(&[path]);
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.hover = card_at(st, p);
                    }
                });
                redraw();
                return LRESULT(0);
            }
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.press = card_at(st, p).map(|i| (i, p));
                }
            });
            let _ = SetCapture(hwnd);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let p = point(lp);
            let start_drag = STATE.with(|s| {
                let mut b = s.borrow_mut();
                let st = b.as_mut()?;
                let hover = card_at(st, p);
                if hover != st.hover {
                    st.hover = hover;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                if !st.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    st.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                let (index, origin) = st.press?;
                let (dx, dy) = (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG));
                if (p.x - origin.x).abs() > dx || (p.y - origin.y).abs() > dy {
                    st.press = None;
                    return Some(targets(st, index));
                }
                None
            });
            if let Some(paths) = start_drag {
                let _ = ReleaseCapture();
                BUSY.store(true, Ordering::Relaxed);
                let result = share::drag(hwnd, &paths);
                BUSY.store(false, Ordering::Relaxed);
                if let Err(e) = result {
                    crate::notify("KELVRA Capture", &e);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let click = STATE.with(|s| s.borrow_mut().as_mut().and_then(|st| st.press.take()));
            if let Some((index, _)) = click {
                click_select(index, key_down(VK_CONTROL.0), key_down(VK_SHIFT.0));
            }
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let p = point(lp);
            let path = STATE.with(|s| s.borrow().as_ref().and_then(|st| card_at(st, p).map(|i| st.cards[i].path.clone())));
            if let Some(path) = path {
                share::open(&path);
            }
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let p = point(lp);
            let index = STATE.with(|s| s.borrow().as_ref().and_then(|st| card_at(st, p)));
            if let Some(i) = index {
                let mut screen = p;
                let _ = ClientToScreen(hwnd, &mut screen);
                menu(hwnd, i, screen);
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wp.0 as u16;
            let ctrl = key_down(VK_CONTROL.0);
            if ctrl && vk == b'A' as u16 {
                select_all();
            } else if ctrl && vk == b'C' as u16 {
                match copy(hwnd, &selected_paths()) {
                    Ok(msg) => crate::notify("KELVRA Capture", &msg),
                    Err(e) => crate::notify("KELVRA Capture", &e),
                }
            } else if vk == VK_ESCAPE.0 {
                let any = !selected_paths().is_empty();
                if any {
                    STATE.with(|s| {
                        if let Some(st) = s.borrow_mut().as_mut() {
                            for c in &mut st.cards {
                                c.selected = false;
                            }
                        }
                    });
                    redraw();
                } else {
                    hide();
                }
            }
            return LRESULT(0);
        }
        // WM_MOUSELEAVE (0x02A3) is not exported where the other window messages are.
        0x02A3 => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.tracking = false;
                    st.hover = None;
                }
            });
            redraw();
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            // Clicking elsewhere clears the selection, so selected captures do not stay pinned on the stack.
            if (wp.0 & 0xFFFF) == WA_INACTIVE as usize {
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        for c in &mut st.cards {
                            c.selected = false;
                            c.seen = Instant::now();
                        }
                    }
                });
                redraw();
            }
            return LRESULT(0);
        }
        WM_TIMER => {
            if wp.0 == TIMER_ID {
                tick();
            }
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().as_mut() {
                    st.scale = (wp.0 & 0xFFFF) as f64 / 96.0;
                    place(st);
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
    use super::{apply_click, expired};
    use std::time::{Duration, Instant};

    #[test]
    fn captures_leave_after_the_set_time_unless_selected() {
        let now = Instant::now();
        let old = now - Duration::from_secs(12);
        let fresh = now - Duration::from_secs(3);
        let cards = [(false, old), (true, old), (false, fresh)];
        assert_eq!(expired(&cards, now, Duration::from_secs(10)), vec![true, false, false]);
    }

    fn run(start: [bool; 4], anchor: Option<usize>, index: usize, ctrl: bool, shift: bool) -> ([bool; 4], Option<usize>) {
        let mut sel = start;
        let mut a = anchor;
        {
            let mut refs: Vec<&mut bool> = sel.iter_mut().collect();
            apply_click(&mut refs, &mut a, index, ctrl, shift);
        }
        (sel, a)
    }

    #[test]
    fn a_plain_click_selects_only_that_capture() {
        assert_eq!(run([true, true, false, false], None, 2, false, false), ([false, false, true, false], Some(2)));
    }

    #[test]
    fn ctrl_click_adds_and_removes_one_capture() {
        assert_eq!(run([true, false, false, false], Some(0), 2, true, false).0, [true, false, true, false]);
        assert_eq!(run([true, false, true, false], Some(0), 2, true, false).0, [true, false, false, false]);
    }

    #[test]
    fn shift_click_selects_the_range_from_the_last_click() {
        assert_eq!(run([false, true, false, false], Some(1), 3, false, true).0, [false, true, true, true]);
        assert_eq!(run([false, false, false, true], Some(3), 0, false, true).0, [true, true, true, true]);
    }
}
