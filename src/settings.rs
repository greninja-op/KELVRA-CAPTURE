//! User settings, stored as JSON in `%APPDATA%\KELVRA Capture\settings.json`. A missing or unreadable file gives
//! the defaults; an unreadable one is kept beside the new one, not overwritten.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Before version 3: plain PrtScn starts a capture. Now kept only to migrate into `bindings`.
    pub print_screen: bool,
    /// Before version 3: Win+PrtScn is taken by KELVRA Capture. Now kept only to migrate into `bindings`.
    pub win_print_screen: bool,
    /// Copy each new capture to the clipboard as an image (replaces the current Ctrl+V item).
    pub copy_after_capture: bool,
    /// Thumbnails appear on the right edge, or the left one.
    pub thumbnails_right: bool,
    /// Folder for new captures. Empty means the Windows Screenshots folder (FOLDERID_Screenshots).
    pub folder: String,
    /// Older save folders that still hold captures. The Library lists them too, so nothing disappears when the save
    /// folder changes.
    pub library_folders: Vec<String>,
    /// Show screenshots Windows saves itself (Win+PrtScn when Windows owns it) on the capture stack and in the Library.
    /// The Windows file is used where it is; nothing is copied.
    pub import_windows_screenshots: bool,
    /// Shortcut per action id (see `keys::Action::id`). An empty string means unassigned. Missing ids use defaults.
    pub bindings: BTreeMap<String, String>,
    /// "grid" or "list".
    pub library_view: String,
    /// Paths marked as favorites.
    pub favorites: Vec<String>,
    /// Seconds a capture stays on the stack before it leaves (the file stays). 0 keeps captures until copied or removed.
    pub hide_after_seconds: u32,
    /// The last dragged region in screen pixels (left, top, right, bottom), for "Repeat last region".
    pub last_region: Option<[i32; 4]>,
    /// Recording: include the microphone.
    pub record_mic: bool,
    /// Recording: include what the PC plays (WASAPI loopback).
    pub record_system_audio: bool,
    /// Recording: draw the pointer into the video.
    pub record_cursor: bool,
    /// Recording: frames per second, 30 or 60.
    pub record_fps: u32,
    /// Settings layout. A file without it is version 0.
    #[serde(default)]
    pub version: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            print_screen: true,
            win_print_screen: true,
            copy_after_capture: true,
            thumbnails_right: false,
            folder: String::new(),
            library_folders: Vec::new(),
            import_windows_screenshots: false,
            bindings: BTreeMap::new(),
            library_view: "grid".into(),
            favorites: Vec::new(),
            hide_after_seconds: 10,
            last_region: None,
            record_mic: false,
            record_system_audio: true,
            record_cursor: true,
            record_fps: 30,
            version: CURRENT_VERSION,
        }
    }
}

pub const CURRENT_VERSION: u32 = 3;

/// Brings settings saved by an older version up to date. `legacy_folder` is where captures went before version 3
/// (`Pictures\KELVRA Capture`) and whether it exists. Returns true when something changed.
pub fn migrate(s: &mut Settings, legacy_folder: Option<PathBuf>) -> bool {
    if s.version >= CURRENT_VERSION {
        return false;
    }
    if s.version < 2 {
        // Version 2: the stack moved to the left edge.
        s.thumbnails_right = false;
    }
    // Version 3: shortcuts became editable bindings, and the default save folder became Windows' Screenshots folder.
    if !s.print_screen {
        s.bindings.entry("region".into()).or_insert_with(String::new);
    }
    if !s.win_print_screen {
        s.bindings.entry("fullscreen".into()).or_insert_with(String::new);
    }
    if s.folder.trim().is_empty() {
        if let Some(old) = legacy_folder {
            let old = old.display().to_string();
            if !s.library_folders.contains(&old) {
                s.library_folders.push(old);
            }
        }
    }
    s.version = CURRENT_VERSION;
    true
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("KELVRA Capture")
}

fn file() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn load() -> Settings {
    let path = file();
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
            Ok(s) => s,
            Err(_) => {
                let _ = std::fs::rename(&path, path.with_extension("unreadable.json"));
                Settings::default()
            }
        },
        Err(_) => Settings::default(),
    }
}

pub fn save(s: &Settings) -> Result<(), String> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Settings could not be saved: {e}"))?;
    let bytes = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    let tmp = file().with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("Settings could not be saved: {e}"))?;
    std::fs::rename(&tmp, file()).map_err(|e| format!("Settings could not be saved: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_files_missing_new_fields_still_load_with_defaults() {
        let s: Settings = serde_json::from_str(r#"{ "print_screen": false }"#).unwrap();
        assert!(!s.print_screen);
        assert!(s.win_print_screen && s.copy_after_capture && !s.thumbnails_right);
        assert_eq!(s.hide_after_seconds, 10);
        assert!(!s.import_windows_screenshots);
        assert_eq!(s.library_view, "grid");
    }

    #[test]
    fn a_file_from_before_versions_is_migrated() {
        let mut s: Settings = serde_json::from_str(r#"{ "thumbnails_right": true }"#).unwrap();
        assert_eq!(s.version, 0);
        assert!(migrate(&mut s, None) && !s.thumbnails_right);
        assert_eq!(s.version, CURRENT_VERSION);
    }

    #[test]
    fn version_two_keeps_the_right_edge_and_turned_off_keys() {
        let mut s: Settings = serde_json::from_str(r#"{ "thumbnails_right": true, "print_screen": false, "version": 2 }"#).unwrap();
        assert!(migrate(&mut s, None));
        assert!(s.thumbnails_right);
        // PrtScn was off, so the region shortcut stays unassigned; Win+PrtScn keeps its default.
        assert_eq!(s.bindings.get("region").map(String::as_str), Some(""));
        assert!(!s.bindings.contains_key("fullscreen"));
        assert!(!migrate(&mut s, None));
    }

    #[test]
    fn the_old_default_folder_stays_in_the_library_after_the_default_changes() {
        let mut s: Settings = serde_json::from_str(r#"{ "version": 2 }"#).unwrap();
        migrate(&mut s, Some(PathBuf::from(r"D:\Pics\KELVRA Capture")));
        assert_eq!(s.library_folders, vec![r"D:\Pics\KELVRA Capture".to_string()]);
        // A custom folder already chosen is kept as the save folder, and no extra folder is added.
        let mut c: Settings = serde_json::from_str(r#"{ "version": 2, "folder": "E:\\Shots" }"#).unwrap();
        migrate(&mut c, Some(PathBuf::from(r"D:\Pics\KELVRA Capture")));
        assert_eq!(c.folder, r"E:\Shots");
        assert!(c.library_folders.is_empty());
    }
}
