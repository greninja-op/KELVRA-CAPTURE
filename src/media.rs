//! Reading captures for display, on worker threads: image sizes from the file header (no decode), scaled thumbnails,
//! a scaled full view with a pixel budget, and video posters and durations from the Windows shell (the same
//! thumbnails File Explorer shows). Nothing here keeps a full-resolution original in memory longer than one decode.

use std::path::Path;

use windows::core::HSTRING;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::Shell::*;

pub fn is_video(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()).map(|x| matches!(x.to_ascii_lowercase().as_str(), "mp4" | "webm" | "mov" | "mkv")).unwrap_or(false)
}

pub fn is_picture(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()).map(|x| matches!(x.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp")).unwrap_or(false)
}

/// Width and height from the image header, without decoding the pixels.
pub fn dimensions(path: &Path) -> Option<(u32, u32)> {
    image::image_dimensions(path).ok().filter(|(w, h)| *w > 0 && *h > 0)
}

/// The size that fits inside `max_w` x `max_h`, keeping the shape, never larger than the original.
pub fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let s = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

/// The size to decode a full view at: the original, unless it has more than `budget` pixels.
pub fn budget_size(w: u32, h: u32, budget: u64) -> (u32, u32) {
    let px = w as u64 * h as u64;
    if px <= budget {
        return (w, h);
    }
    let s = (budget as f64 / px as f64).sqrt();
    (((w as f64 * s) as u32).max(1), ((h as f64 * s) as u32).max(1))
}

/// A decoded picture scaled to fit `max_w` x `max_h` (thumbnails) or to a pixel budget (full view), as BGRA.
/// Returns (pixels, width, height, original size).
pub fn decode(path: &Path, target: Target) -> Option<(Vec<u8>, u32, u32, (u32, u32))> {
    let img = image::open(path).ok()?;
    let (ow, oh) = (img.width(), img.height());
    if ow == 0 || oh == 0 {
        return None;
    }
    let (tw, th) = match target {
        Target::Fit(mw, mh) => fit_size(ow, oh, mw, mh),
        Target::Budget(px) => budget_size(ow, oh, px),
    };
    let rgba = if (tw, th) == (ow, oh) {
        img.to_rgba8()
    } else if matches!(target, Target::Fit(..)) {
        img.thumbnail_exact(tw, th).to_rgba8()
    } else {
        img.resize_exact(tw, th, image::imageops::FilterType::Triangle).to_rgba8()
    };
    let mut px = rgba.into_raw();
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    Some((px, tw, th, (ow, oh)))
}

#[derive(Clone, Copy)]
pub enum Target {
    Fit(u32, u32),
    Budget(u64),
}

/// Prepares COM on a worker thread for the shell calls below.
pub fn init_worker() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// A video's poster frame as File Explorer shows it, as BGRA. Needs `init_worker` on this thread.
pub fn shell_thumbnail(path: &Path, size: i32) -> Option<(Vec<u8>, u32, u32)> {
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
        // A real frame only: without THUMBNAILONLY the shell falls back to the player app's icon.
        let bitmap = factory.GetImage(SIZE { cx: size, cy: size }, SIIGBF_BIGGERSIZEOK | SIIGBF_THUMBNAILONLY).ok()?;
        let mut info = BITMAP::default();
        GetObjectW(HGDIOBJ(bitmap.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut info as *mut _ as *mut _));
        let (w, h) = (info.bmWidth, info.bmHeight.abs());
        if w <= 0 || h <= 0 {
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let dc = CreateCompatibleDC(None);
        let rows = GetDIBits(dc, bitmap, 0, h as u32, Some(px.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        if rows == 0 {
            return None;
        }
        // Opaque, so the poster draws the same on any surface.
        for p in px.chunks_exact_mut(4) {
            p[3] = 255;
        }
        Some((px, w as u32, h as u32))
    }
}

/// A video's length in whole seconds, from the shell's media properties. Needs `init_worker` on this thread.
pub fn duration_seconds(path: &Path) -> Option<u64> {
    unsafe {
        let item: IShellItem2 = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
        let units = item.GetUInt64(&windows::Win32::Storage::EnhancedStorage::PKEY_Media_Duration).ok()?;
        // 100-nanosecond units.
        Some(units / 10_000_000)
    }
}

pub fn format_duration(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_keep_their_shape() {
        assert_eq!(fit_size(400, 100, 200, 200), (200, 50));
        assert_eq!(fit_size(20, 10, 200, 200), (20, 10));
        let (w, h) = budget_size(2000, 40_000, 20_000_000);
        assert!(w as u64 * h as u64 <= 20_000_000);
        assert!(((h as f64 / w as f64) - 20.0).abs() < 0.1);
        assert_eq!(budget_size(1920, 1080, 20_000_000), (1920, 1080));
    }

    #[test]
    fn durations_read_like_a_player() {
        assert_eq!(format_duration(7), "0:07");
        assert_eq!(format_duration(125), "2:05");
        assert_eq!(format_duration(3725), "1:02:05");
    }

    #[test]
    fn file_types_are_told_apart() {
        assert!(is_video(Path::new("a.MP4")) && !is_video(Path::new("a.png")));
        assert!(is_picture(Path::new("a.PNG")) && !is_picture(Path::new("a.mp4")));
    }
}
