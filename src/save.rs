//! Saving captures: file names, the captures folder, PNG encoding and an atomic write. A capture is published
//! under its final name only after the whole file is written, and the file stays on disk after its thumbnail
//! closes, so an app can finish importing or uploading it.

use std::path::{Path, PathBuf};

/// `KELVRA Capture 2026-11-23 141530.png`, with ` (2)` and so on when that name is taken.
pub fn file_name(stamp: &str, taken: impl Fn(&str) -> bool) -> String {
    let base = format!("KELVRA Capture {stamp}");
    let first = format!("{base}.png");
    if !taken(&first) {
        return first;
    }
    (2..10_000).map(|n| format!("{base} ({n}).png")).find(|n| !taken(n)).unwrap_or_else(|| format!("{base} (x).png"))
}

pub fn stamp_now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H%M%S").to_string()
}

fn known_folder(id: &windows::core::GUID, create: bool) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_CREATE, KNOWN_FOLDER_FLAG};
    let flags = if create { KF_FLAG_CREATE } else { KNOWN_FOLDER_FLAG(0) };
    unsafe {
        SHGetKnownFolderPath(id, flags, None).ok().and_then(|p| {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            (!s.is_empty()).then(|| PathBuf::from(s))
        })
    }
}

/// The current user's Windows Screenshots folder (FOLDERID_Screenshots), wherever it has been moved or redirected
/// (for example to OneDrive). Windows creates it on first use; this asks Windows to create it if needed.
pub fn screenshots_folder() -> Option<PathBuf> {
    known_folder(&windows::Win32::UI::Shell::FOLDERID_Screenshots, true)
}

/// The default save folder: the Windows Screenshots folder. If Windows cannot report one, `Pictures\Screenshots`.
pub fn default_folder() -> PathBuf {
    screenshots_folder().unwrap_or_else(|| {
        known_folder(&windows::Win32::UI::Shell::FOLDERID_Pictures, false)
            .unwrap_or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join("Pictures"))
            .join("Screenshots")
    })
}

/// Where versions before 0.3 saved captures: `Pictures\KELVRA Capture`. Returned only when it exists.
pub fn legacy_folder() -> Option<PathBuf> {
    let dir = known_folder(&windows::Win32::UI::Shell::FOLDERID_Pictures, false)?.join("KELVRA Capture");
    dir.is_dir().then_some(dir)
}

/// Checks that new captures can be written to `folder`, by creating and removing a small file there.
pub fn check_writable(folder: &Path) -> Result<(), String> {
    if !folder.is_dir() {
        return Err(format!("{} is not available. Connect the drive or choose another folder.", folder.display()));
    }
    let probe = folder.join(format!(".kelvra-capture-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"ok").map_err(|e| describe(e, folder))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// The Windows folder picker. Returns the chosen folder, or `None` when cancelled.
pub fn pick_folder(owner: windows::Win32::Foundation::HWND, start: &Path) -> Option<PathBuf> {
    use windows::core::HSTRING;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::*;
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dialog.GetOptions().ok()?;
        let _ = dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
        let _ = dialog.SetTitle(&HSTRING::from("Choose where KELVRA Capture saves screenshots"));
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(start.as_os_str()), None) {
            let _ = dialog.SetFolder(&item);
        }
        dialog.Show(Some(owner)).ok()?;
        let item = dialog.GetResult().ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = name.to_string().unwrap_or_default();
        windows::Win32::System::Com::CoTaskMemFree(Some(name.0 as *const _));
        (!s.is_empty()).then(|| PathBuf::from(s))
    }
}

/// BGRA (as captured) to RGBA (as PNG wants), with full opacity.
pub fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut out = bgra.to_vec();
    for px in out.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    out
}

pub fn encode_png(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    encode_png_alpha(bgra, width, height, false)
}

/// As `encode_png`; with `keep_alpha` the alpha channel is written as it is instead of forced opaque.
pub fn encode_png_alpha(bgra: &[u8], width: u32, height: u32, keep_alpha: bool) -> Result<Vec<u8>, String> {
    let rgba = if keep_alpha {
        let mut out = bgra.to_vec();
        for px in out.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        out
    } else {
        bgra_to_rgba(bgra)
    };
    let img = image::RgbaImage::from_raw(width, height, rgba).ok_or("The capture has an unexpected size.")?;
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| format!("The capture could not be encoded as PNG: {e}"))?;
    Ok(png)
}

/// Writes `bytes` to `folder/name` through a temporary file, so no half-written file ever has the final name.
pub fn write_atomic(folder: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    std::fs::create_dir_all(folder).map_err(|e| describe(e, folder))?;
    let path = folder.join(name);
    let tmp = folder.join(format!("{name}.part"));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp).map_err(|e| describe(e, &tmp))?;
        f.write_all(bytes).map_err(|e| describe(e, &tmp))?;
        f.sync_all().map_err(|e| describe(e, &tmp))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        describe(e, &path)
    })?;
    Ok(path)
}

fn describe(e: std::io::Error, path: &Path) -> String {
    let hint = match e.raw_os_error() {
        Some(112) | Some(39) => " The disk is full.",
        _ if e.kind() == std::io::ErrorKind::PermissionDenied => " KELVRA Capture cannot write to that folder.",
        _ => "",
    };
    format!("The capture could not be saved to {}: {e}.{hint}", path.display())
}

/// Scales a BGRA image to fit inside `max_w` x `max_h`, keeping its shape. Returns (pixels, width, height).
pub fn thumbnail(bgra: &[u8], width: u32, height: u32, max_w: u32, max_h: u32) -> (Vec<u8>, u32, u32) {
    let scale = (max_w as f64 / width as f64).min(max_h as f64 / height as f64).min(1.0);
    let tw = ((width as f64 * scale).round() as u32).max(1);
    let th = ((height as f64 * scale).round() as u32).max(1);
    let Some(img) = image::RgbaImage::from_raw(width, height, bgra.to_vec()) else {
        return (vec![0; (tw * th * 4) as usize], tw, th);
    };
    // The channels stay in BGRA order; resizing treats them the same.
    let small = image::imageops::resize(&img, tw, th, image::imageops::FilterType::Triangle);
    (small.into_raw(), tw, th)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_stable_and_never_overwrite() {
        assert_eq!(file_name("2026-11-23 141530", |_| false), "KELVRA Capture 2026-11-23 141530.png");
        let taken = ["KELVRA Capture s.png", "KELVRA Capture s (2).png"];
        assert_eq!(file_name("s", |n| taken.contains(&n)), "KELVRA Capture s (3).png");
    }

    #[test]
    fn channel_order_is_swapped_for_png() {
        assert_eq!(bgra_to_rgba(&[1, 2, 3, 0]), vec![3, 2, 1, 255]);
    }

    #[test]
    fn a_saved_png_reads_back_with_the_same_pixels() {
        let dir = std::env::temp_dir().join(format!("kelvra-capture-save-{}", std::process::id()));
        let bgra: Vec<u8> = [10u8, 20, 30, 255].repeat(6);
        let png = encode_png(&bgra, 3, 2).unwrap();
        let path = write_atomic(&dir, "t.png", &png).unwrap();
        assert!(!dir.join("t.png.part").exists());
        let back = image::open(&path).unwrap().to_rgba8();
        assert_eq!(back.dimensions(), (3, 2));
        assert_eq!(back.get_pixel(0, 0).0, [30, 20, 10, 255]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn thumbnails_keep_the_shape_and_never_upscale() {
        let (_, w, h) = thumbnail(&vec![0; 400 * 100 * 4], 400, 100, 200, 200);
        assert_eq!((w, h), (200, 50));
        let (_, w, h) = thumbnail(&vec![0; 20 * 10 * 4], 20, 10, 200, 200);
        assert_eq!((w, h), (20, 10));
    }
}
