//! "Import Windows screenshots into Capture": when Windows itself saves a screenshot (for example Win+PrtScn while
//! Windows owns that shortcut), the new file appears on the capture stack and in the Library. The Windows file stays
//! where it is and is used in place; nothing is copied, so each screenshot is one Library entry.
//!
//! The Screenshots folder is polled every second on a worker thread. A file is shown once, after its size has stopped
//! changing and it opens. Files KELVRA Capture wrote itself are skipped, so saving into the same folder never
//! produces a second entry. Imports never touch the clipboard.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// A Windows screenshot is ready. `lparam` is a `Box<PathBuf>`.
pub const WM_APP_IMPORTED: u32 = WM_APP + 6;

static ENABLED: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static HOST: AtomicIsize = AtomicIsize::new(0);

/// Files written by KELVRA Capture, by lower-cased full path.
static OURS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn key(p: &Path) -> String {
    p.display().to_string().to_lowercase()
}

/// Records a file KELVRA Capture is about to write, so the watcher never imports it.
pub fn mark_ours(path: &Path) {
    if let Ok(mut g) = OURS.lock() {
        g.get_or_insert_with(HashSet::new).insert(key(path));
    }
}

fn is_ours(path: &Path) -> bool {
    OURS.lock().map(|g| g.as_ref().map(|s| s.contains(&key(path))).unwrap_or(false)).unwrap_or(false)
}

/// Whether a file name is one KELVRA Capture gives its own captures.
pub fn is_kelvra_name(name: &str) -> bool {
    name.starts_with("KELVRA Capture ") || name.starts_with("KELVRA Recording ")
}

/// Image types Windows writes to the Screenshots folder.
pub fn is_image(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()).map(|x| matches!(x.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg")).unwrap_or(false)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// What a poll decided, kept pure for tests: which files are new and complete.
fn ready(seen: &mut HashSet<String>, pending: &mut HashMap<String, u64>, listing: &[(PathBuf, u64)], ours: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for (path, len) in listing {
        let k = key(path);
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if seen.contains(&k) || !is_image(path) || name.ends_with(".part") {
            continue;
        }
        if ours(path) || is_kelvra_name(name) {
            seen.insert(k);
            continue;
        }
        // Complete once the size is the same on two polls in a row.
        match pending.get(&k) {
            Some(prev) if *prev == *len && *len > 0 => {
                pending.remove(&k);
                seen.insert(k);
                out.push(path.clone());
            }
            _ => {
                pending.insert(k, *len);
            }
        }
    }
    out
}

fn list(folder: &Path) -> Vec<(PathBuf, u64)> {
    std::fs::read_dir(folder)
        .map(|rd| rd.flatten().filter_map(|e| Some((e.path(), e.metadata().ok().filter(|m| m.is_file())?.len()))).collect())
        .unwrap_or_default()
}

/// Starts the watcher once. Files already in the folder when it starts are not imported.
pub fn start(host: HWND) {
    HOST.store(host.0 as isize, Ordering::Relaxed);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("kelvra-capture-import".into()).spawn(|| {
        let mut folder: Option<PathBuf> = None;
        let mut seen: HashSet<String> = HashSet::new();
        let mut pending: HashMap<String, u64> = HashMap::new();
        let mut was_on = false;
        loop {
            std::thread::sleep(Duration::from_millis(1000));
            let on = ENABLED.load(Ordering::Relaxed);
            if !on {
                was_on = false;
                continue;
            }
            // Re-read the folder each pass: the user may move or redirect it.
            let now = crate::save::screenshots_folder();
            if now != folder || !was_on {
                folder = now;
                seen = folder.as_deref().map(list).unwrap_or_default().into_iter().map(|(p, _)| key(&p)).collect();
                pending.clear();
                was_on = true;
                continue;
            }
            let Some(dir) = folder.as_deref() else { continue };
            for path in ready(&mut seen, &mut pending, &list(dir), is_ours) {
                if std::fs::File::open(&path).is_err() {
                    // Still being written; try on the next pass.
                    seen.remove(&key(&path));
                    continue;
                }
                let boxed = Box::into_raw(Box::new(path));
                unsafe {
                    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
                    if PostMessageW(Some(host), WM_APP_IMPORTED, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                        drop(Box::from_raw(boxed));
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_windows_screenshot_is_imported_once_after_it_stops_growing() {
        let mut seen = HashSet::new();
        let mut pending = HashMap::new();
        let shot = PathBuf::from(r"C:\S\Screenshot 2026-12-12 101010.png");
        let none = |_: &Path| false;
        assert!(ready(&mut seen, &mut pending, &[(shot.clone(), 100)], none).is_empty());
        assert!(ready(&mut seen, &mut pending, &[(shot.clone(), 900)], none).is_empty());
        assert_eq!(ready(&mut seen, &mut pending, &[(shot.clone(), 900)], none), vec![shot.clone()]);
        assert!(ready(&mut seen, &mut pending, &[(shot.clone(), 900)], none).is_empty());
    }

    #[test]
    fn files_kelvra_wrote_and_partial_files_are_never_imported() {
        let mut seen = HashSet::new();
        let mut pending = HashMap::new();
        let ours = PathBuf::from(r"C:\S\custom-name.png");
        let named = PathBuf::from(r"C:\S\KELVRA Capture 2026-12-12 101010.png");
        let part = PathBuf::from(r"C:\S\KELVRA Capture x.png.part");
        let text = PathBuf::from(r"C:\S\notes.txt");
        let listing = [(ours.clone(), 5), (named, 5), (part, 5), (text, 5)];
        let mine = |p: &Path| p == ours.as_path();
        for _ in 0..3 {
            assert!(ready(&mut seen, &mut pending, &listing, mine).is_empty());
        }
    }
}
