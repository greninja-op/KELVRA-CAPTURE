//! What Win+PrtScn captures: the app the user is in, cropped to its window and never the taskbar. In a web browser
//! (Chrome, Edge, Brave, Vivaldi, Opera) it is only the web page, without tabs, address bar or bookmarks.

use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Browsers whose page is drawn in its own child window (Chromium based).
const BROWSERS: [&str; 7] = ["chrome.exe", "msedge.exe", "brave.exe", "vivaldi.exe", "opera.exe", "chromium.exe", "arc.exe"];

/// Windows that are not an app: the desktop and the taskbar.
const SHELL_CLASSES: [&str; 5] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "NotifyIconOverflowWindow"];

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn exe_of(hwnd: HWND) -> String {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(process);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit('\\').next().unwrap_or_default().to_ascii_lowercase()
    }
}

pub fn is_browser_exe(exe: &str) -> bool {
    BROWSERS.contains(&exe)
}

pub fn intersect(a: RECT, b: RECT) -> Option<RECT> {
    let r = RECT { left: a.left.max(b.left), top: a.top.max(b.top), right: a.right.min(b.right), bottom: a.bottom.min(b.bottom) };
    (r.right - r.left >= 8 && r.bottom - r.top >= 8).then_some(r)
}

fn area(r: &RECT) -> i64 {
    (r.right - r.left) as i64 * (r.bottom - r.top) as i64
}

/// The visible bounds of a window, without the invisible resize border Windows adds around it.
fn bounds(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    let got = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32)
    };
    if got.is_err() && unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
        return None;
    }
    Some(r)
}

fn work_area(hwnd: HWND) -> RECT {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut info);
        info.rcWork
    }
}

/// The largest visible page area of a Chromium browser window.
fn browser_page(root: HWND) -> Option<RECT> {
    unsafe extern "system" fn each(child: HWND, data: LPARAM) -> BOOL {
        let best = &mut *(data.0 as *mut Option<RECT>);
        if class_of(child) == "Chrome_RenderWidgetHostHWND" && IsWindowVisible(child).as_bool() {
            let mut r = RECT::default();
            if GetWindowRect(child, &mut r).is_ok() && best.map(|b| area(&r) > area(&b)).unwrap_or(true) {
                *best = Some(r);
            }
        }
        BOOL(1)
    }
    let mut best: Option<RECT> = None;
    unsafe {
        let _ = EnumChildWindows(Some(root), Some(each), LPARAM(&mut best as *mut _ as isize));
    }
    best
}

/// What to capture for a top-level window, in screen pixels: the web page in a browser, else the window. Either way it
/// is clipped to the monitor's work area, so the taskbar is never included.
pub fn window_rect(root: HWND) -> Option<RECT> {
    let outer = bounds(root)?;
    let work = work_area(root);
    if is_browser_exe(&exe_of(root)) {
        if let Some(page) = browser_page(root).and_then(|p| intersect(p, outer)) {
            return intersect(page, work);
        }
    }
    intersect(outer, work)
}

/// True for the desktop, the taskbar and KELVRA Capture's own windows, none of which is "the app you are in".
fn not_an_app(hwnd: HWND) -> bool {
    let class = class_of(hwnd);
    if SHELL_CLASSES.contains(&class.as_str()) || class.starts_with("KelvraCapture") {
        return true;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid == std::process::id()
}

/// The rectangle Win+PrtScn captures: the foreground app, or the work area of the monitor under the pointer when the
/// desktop or taskbar has focus.
pub fn foreground() -> RECT {
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() {
            let root = GetAncestor(fg, GA_ROOT);
            let root = if root.is_invalid() { fg } else { root };
            if !not_an_app(root) && !IsIconic(root).as_bool() {
                if let Some(r) = window_rect(root) {
                    return r;
                }
            }
        }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        crate::screen::work_area_near(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_maximized_window_is_clipped_to_the_work_area_so_the_taskbar_is_left_out() {
        // A maximized window on 1920x1080 reaches past the screen edges; the taskbar takes the bottom 60 pixels.
        let window = RECT { left: -9, top: -9, right: 1929, bottom: 1029 };
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1020 };
        assert_eq!(intersect(window, work), Some(RECT { left: 0, top: 0, right: 1920, bottom: 1020 }));
    }

    #[test]
    fn only_chromium_browsers_get_the_page_only_crop() {
        assert!(is_browser_exe("chrome.exe") && is_browser_exe("msedge.exe"));
        // Electron apps (Kiro, Antigravity, VS Code) draw their whole window in the same kind of child window.
        assert!(!is_browser_exe("code.exe") && !is_browser_exe("kiro.exe"));
    }
}
