//! "Start with Windows": a value under HKCU\...\Run, set only when the user ticks it in the tray menu.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::*;

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: PCWSTR = w!("KELVRA Capture");

pub fn enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, RRF_RT_REG_SZ, None, None, None) == ERROR_SUCCESS }
}

/// When start-up is on, rewrites the entry for this copy of the exe (it may have been installed somewhere new) and
/// with `--background`, so signing in does not open the main window.
pub fn refresh() {
    if enabled() {
        let _ = set(true);
    }
}

pub fn set(on: bool) -> Result<(), String> {
    unsafe {
        if !on {
            let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE);
            return if r == ERROR_SUCCESS || r.0 == 2 { Ok(()) } else { Err(format!("Windows refused the change (error {}).", r.0)) };
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let command = format!("\"{}\" --background", exe.display());
        let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
        let mut key = HKEY::default();
        let r = RegCreateKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None);
        if r != ERROR_SUCCESS {
            return Err(format!("Windows refused the change (error {}).", r.0));
        }
        let r = RegSetValueExW(key, VALUE, None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(key);
        if r == ERROR_SUCCESS { Ok(()) } else { Err(format!("Windows refused the change (error {}).", r.0)) }
    }
}
