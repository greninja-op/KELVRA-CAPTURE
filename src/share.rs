//! Getting a capture into other apps: native file drag (the same data object File Explorer uses), Copy Image,
//! Copy File, Copy Path, Show in Folder and Open. Nothing here uploads or sends anything.

use std::path::{Path, PathBuf};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows::Win32::System::Com::{IBindCtx, IDataObject};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::{IDropSource, OleFlushClipboard, OleSetClipboard, DROPEFFECT_COPY};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;

/// A shell data object for `paths`: what File Explorer hands out when files are dragged or copied. Browsers,
/// editors and chat apps receive real files from it.
pub fn data_object(paths: &[PathBuf]) -> Result<IDataObject, String> {
    if paths.is_empty() {
        return Err("Nothing to share.".into());
    }
    unsafe {
        let mut pidls = Vec::with_capacity(paths.len());
        for p in paths {
            let pidl = ILCreateFromPathW(&HSTRING::from(p.as_os_str()));
            if pidl.is_null() {
                for q in &pidls {
                    ILFree(Some(*q as *const ITEMIDLIST));
                }
                return Err(format!("{} is missing. It may have been moved or deleted.", p.display()));
            }
            pidls.push(pidl);
        }
        let list: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const ITEMIDLIST).collect();
        let result = SHCreateShellItemArrayFromIDLists(&list)
            .and_then(|items| items.BindToHandler::<_, IDataObject>(None::<&IBindCtx>, &BHID_DataObject));
        for p in pidls {
            ILFree(Some(p as *const ITEMIDLIST));
        }
        result.map_err(|e| format!("The files could not be prepared for sharing: {e}"))
    }
}

/// Native drag and drop of `paths`, as if dragged from File Explorer. Returns once the drop ends.
pub fn drag(owner: HWND, paths: &[PathBuf]) -> Result<(), String> {
    let data = data_object(paths)?;
    unsafe {
        SHDoDragDrop(Some(owner), &data, None::<&IDropSource>, DROPEFFECT_COPY)
            .map(|_| ())
            .map_err(|e| format!("The drag did not finish: {e}"))
    }
}

/// Copy File: the files themselves, so Paste in Explorer, a browser or a chat app adds them.
pub fn copy_files(paths: &[PathBuf]) -> Result<(), String> {
    let data = data_object(paths)?;
    unsafe {
        OleSetClipboard(&data).map_err(|e| format!("The clipboard is busy: {e}"))?;
        // Keeps the files on the clipboard after KELVRA Capture exits.
        let _ = OleFlushClipboard();
    }
    Ok(())
}

fn global_bytes(bytes: &[u8]) -> Result<HANDLE, String> {
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).map_err(|e| e.to_string())?;
        let ptr = GlobalLock(mem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(Some(mem));
            return Err("Memory for the clipboard could not be locked.".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let _ = GlobalUnlock(mem);
        Ok(HANDLE(mem.0))
    }
}

/// Bytes in a 24-bit DIB row, padded to 4 bytes.
fn row_24(width: u32) -> usize {
    (width as usize * 3).div_ceil(4) * 4
}

/// The size of the bitmap Copy Image puts on the clipboard. Windows clipboard history keeps items under 4 MB.
pub fn dib_size(width: u32, height: u32) -> usize {
    std::mem::size_of::<BITMAPINFOHEADER>() + row_24(width) * height as usize
}

/// Microsoft documents a 4 MB limit per clipboard history item.
pub const HISTORY_LIMIT: usize = 4 * 1024 * 1024;

/// A bottom-up 24-bit DIB (header + pixels) from top-down BGRA. Screenshots are opaque, so dropping the alpha byte
/// loses nothing and keeps more captures under the clipboard history limit.
pub fn dib_bytes(bgra: &[u8], width: u32, height: u32) -> Vec<u8> {
    let row = row_24(width);
    let header = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        biHeight: height as i32,
        biPlanes: 1,
        biBitCount: 24,
        biCompression: BI_RGB.0,
        biSizeImage: (row * height as usize) as u32,
        ..Default::default()
    };
    let mut out = Vec::with_capacity(dib_size(width, height));
    let head: &[u8] = unsafe {
        std::slice::from_raw_parts(&header as *const _ as *const u8, std::mem::size_of::<BITMAPINFOHEADER>())
    };
    out.extend_from_slice(head);
    let src_row = width as usize * 4;
    let mut line = vec![0u8; row];
    for y in (0..height as usize).rev() {
        for (x, px) in bgra[y * src_row..(y + 1) * src_row].chunks_exact(4).enumerate() {
            line[x * 3..x * 3 + 3].copy_from_slice(&px[..3]);
        }
        out.extend_from_slice(&line);
    }
    out
}

/// The largest size, keeping the shape, whose clipboard bitmap fits under the history limit. `None` when it already
/// fits.
pub fn smaller_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if dib_size(width, height) < HISTORY_LIMIT {
        return None;
    }
    let mut s = (HISTORY_LIMIT as f64 / dib_size(width, height) as f64).sqrt();
    loop {
        let (w, h) = (((width as f64 * s) as u32).max(1), ((height as f64 * s) as u32).max(1));
        if dib_size(w, h) < HISTORY_LIMIT {
            return Some((w, h));
        }
        s *= 0.98;
    }
}

/// Whether Windows clipboard history (Win+V) is turned on for this user. `None` when Windows does not say.
pub fn clipboard_history_enabled() -> Option<bool> {
    use windows::core::w;
    use windows::Win32::System::Registry::*;
    let mut value = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Software\\Microsoft\\Clipboard"), w!("EnableClipboardHistory"), RRF_RT_REG_DWORD, None, Some(&mut value as *mut _ as *mut _), Some(&mut size))
    };
    (r.0 == 0).then_some(value != 0)
}

/// Opens a Windows Settings page, for example `ms-settings:clipboard`.
pub fn open_settings(uri: &str) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(uri), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

struct Clipboard;

impl Clipboard {
    fn open(owner: HWND) -> Result<Clipboard, String> {
        // Another app may hold the clipboard for a moment; retry briefly.
        for _ in 0..10 {
            if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                unsafe {
                    let _ = EmptyClipboard();
                }
                return Ok(Clipboard);
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        Err("Another app is using the clipboard. Try again.".into())
    }

    fn put(&self, format: u32, bytes: &[u8]) -> Result<(), String> {
        let handle = global_bytes(bytes)?;
        unsafe { SetClipboardData(format, Some(handle)) }.map(|_| ()).map_err(|e| e.to_string())
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Copy Image: the full-resolution image, as a bitmap and as PNG, for pasting into chats, documents and editors.
pub fn copy_image(owner: HWND, bgra: &[u8], width: u32, height: u32, png: Option<&[u8]>) -> Result<(), String> {
    let clip = Clipboard::open(owner)?;
    clip.put(CF_DIB, &dib_bytes(bgra, width, height))?;
    if let Some(png) = png {
        let format = unsafe { RegisterClipboardFormatW(w!("PNG")) };
        if format != 0 {
            let _ = clip.put(format, png);
        }
    }
    Ok(())
}

/// Copy Path: plain text, without quotes.
pub fn copy_text(owner: HWND, text: &str) -> Result<(), String> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
    let clip = Clipboard::open(owner)?;
    clip.put(CF_UNICODETEXT, bytes)
}

/// Opens File Explorer with the file selected, for upload pages that only offer a file picker.
pub fn show_in_folder(path: &Path) -> Result<(), String> {
    unsafe {
        let pidl = ILCreateFromPathW(&HSTRING::from(path.as_os_str()));
        if pidl.is_null() {
            return Err("The capture file is missing.".into());
        }
        let result = SHOpenFolderAndSelectItems(pidl, None, 0);
        ILFree(Some(pidl as *const ITEMIDLIST));
        result.map_err(|e| format!("File Explorer did not open: {e}"))
    }
}

/// Opens a file or folder in its default app.
pub fn open(path: &Path) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(path.as_os_str()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// BGRA pixels of a saved PNG, for Copy Image after the capture has left memory.
pub fn read_bgra(path: &Path) -> Result<(Vec<u8>, u32, u32, Vec<u8>), String> {
    let bytes = std::fs::read(path).map_err(|_| "The capture file is missing.".to_string())?;
    let img = image::load_from_memory(&bytes).map_err(|e| format!("The capture could not be read: {e}"))?.to_rgba8();
    let (w, h) = img.dimensions();
    let mut px = img.into_raw();
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    Ok((px, w, h, bytes))
}

#[cfg(test)]
mod tests {
    use super::dib_bytes;

    #[test]
    fn dib_rows_are_bottom_up_after_the_header() {
        // 1x2 image: top pixel 1, bottom pixel 2. Rows are 3 bytes padded to 4.
        let bgra = [1u8, 1, 1, 255, 2, 2, 2, 255];
        let dib = dib_bytes(&bgra, 1, 2);
        let head = std::mem::size_of::<windows::Win32::Graphics::Gdi::BITMAPINFOHEADER>();
        assert_eq!(dib.len(), head + 8);
        assert_eq!(&dib[head..head + 4], &[2, 2, 2, 0]);
        assert_eq!(&dib[head + 4..], &[1, 1, 1, 0]);
    }

    #[test]
    fn large_captures_get_a_smaller_size_under_the_history_limit() {
        use super::{dib_size, smaller_size, HISTORY_LIMIT};
        // 1280x720 at 24 bits is about 2.6 MB: fits as it is.
        assert_eq!(smaller_size(1280, 720), None);
        // A 2560x1600 screen is about 11.7 MB: scaled down with the same shape.
        let (w, h) = smaller_size(2560, 1600).unwrap();
        assert!(dib_size(w, h) < HISTORY_LIMIT);
        assert!(((w as f64 / h as f64) - 1.6).abs() < 0.01);
        assert!(w > 1000);
    }
}
