//! Text recognition for captures, through the OCR engine built into Windows (Windows.Media.Ocr).
//!
//! `recognize` reads the text in a BGRA image and returns it line by line, with each word's rectangle in image
//! pixels. Images are scaled to suit the engine: narrow images are enlarged 2x for accuracy, images wider than the
//! engine's limit are reduced, and long screenshots are read in overlapping horizontal strips that are merged back
//! into one result. `sensitive` finds private details (email addresses, phone and card numbers, IBANs, IP
//! addresses, API keys and tokens) in a result so they can be redacted.
//!
//! The module also keeps a search index of the text in saved captures: `index_in_background` reads files on one
//! low-priority worker thread, newest first, and `search` answers from memory. The index is stored as JSON in the
//! app's config folder and is written atomically.
//!
//! Every function here can be called from any thread. Calls that reach the OCR engine join the thread to the
//! Windows Runtime multithreaded apartment for their duration and block until the engine finishes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapTransform, ColorManagementMode, ExifOrientationMode,
    SoftwareBitmap,
};
use windows::Media::Ocr as wocr;
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};
use windows::Win32::Foundation::RECT;

/// One recognised word and its bounding box, in pixels of the image passed in.
#[derive(Clone, Debug)]
pub struct OcrWord {
    pub text: String,
    pub rect: RECT,
}

/// One recognised line of text: its text as the engine joined it, and its words in reading order.
#[derive(Clone, Debug)]
pub struct OcrLine {
    pub text: String,
    pub words: Vec<OcrWord>,
}

/// A private detail found in recognised text. `kind` is one of the `KIND_*` labels, `text` is the matched text
/// and `rect` covers every word that makes up the match, in image pixels.
#[derive(Clone, Debug)]
pub struct Sensitive {
    pub kind: &'static str,
    pub text: String,
    pub rect: RECT,
}

/// `Sensitive::kind` for an email address.
pub const KIND_EMAIL: &str = "Email address";
/// `Sensitive::kind` for a phone number.
pub const KIND_PHONE: &str = "Phone number";
/// `Sensitive::kind` for a payment card number (Luhn-valid).
pub const KIND_CARD: &str = "Card number";
/// `Sensitive::kind` for an IBAN (checksum-valid).
pub const KIND_IBAN: &str = "IBAN";
/// `Sensitive::kind` for an IPv4 address.
pub const KIND_IP: &str = "IP address";
/// `Sensitive::kind` for an API key or a long random-looking token.
pub const KIND_KEY: &str = "API key";
/// `Sensitive::kind` for a JSON Web Token.
pub const KIND_JWT: &str = "Access token";

/// The error returned when Windows has no OCR language for this user.
const NO_LANGUAGE: &str = "Text cannot be read because no Windows OCR language is installed. In Settings, open Time & \
language > Language & region, add a language that includes Optical character recognition, then try again.";

/// Width under which an image is enlarged 2x before recognition, for accuracy on small text.
const UPSCALE_BELOW: u32 = 800;
/// Rows shared by two neighbouring strips of a long image, in source pixels (before scaling).
const STRIP_OVERLAP: u32 = 300;
/// Images with more pixels than this are not read (200 megapixels).
const MAX_PIXELS: u64 = 200_000_000;
/// Most files kept in the search index; the oldest files are dropped first.
const MAX_ENTRIES: usize = 5000;
/// Most characters of text kept per file in the search index.
const MAX_TEXT_CHARS: usize = 20_000;
/// The worker writes the index after this many newly read files, and again when the queue empties.
const SAVE_EVERY: usize = 20;

// ---------------------------------------------------------------------------------------------------------------
// Windows Runtime plumbing
// ---------------------------------------------------------------------------------------------------------------

/// Joins the current thread to the multithreaded apartment while alive. A thread that is already in an apartment
/// (for example a UI thread in a single-threaded one) keeps it; the engine works from either.
struct Apartment(bool);

impl Apartment {
    fn enter() -> Apartment {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Apartment(hr.is_ok())
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// An OCR engine for the user's profile languages, or else for the first language Windows can recognise.
fn engine() -> Result<wocr::OcrEngine, String> {
    if let Ok(engine) = wocr::OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(engine);
    }
    if let Ok(languages) = wocr::OcrEngine::AvailableRecognizerLanguages() {
        for language in &languages {
            if let Ok(engine) = wocr::OcrEngine::TryCreateFromLanguage(&language) {
                return Ok(engine);
            }
        }
    }
    Err(NO_LANGUAGE.to_string())
}

fn engine_error(e: windows::core::Error) -> String {
    format!("The text could not be read: Windows OCR reported \"{}\".", e.message().trim())
}

/// True when Windows has an OCR language this user can use, so `recognize` can work.
pub fn available() -> bool {
    let _apartment = Apartment::enter();
    engine().is_ok()
}

/// A word as the engine reports it, in pixels of the bitmap it was given.
struct RawWord {
    text: String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// Recognises one bitmap that is already within the engine's size limit. `bgra` must be `w * h * 4` bytes.
fn recognize_bitmap(engine: &wocr::OcrEngine, bgra: &[u8], w: u32, h: u32) -> Result<Vec<(String, Vec<RawWord>)>, String> {
    let writer = DataWriter::new().map_err(engine_error)?;
    writer.WriteBytes(bgra).map_err(engine_error)?;
    let buffer = writer.DetachBuffer().map_err(engine_error)?;
    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        w as i32,
        h as i32,
        BitmapAlphaMode::Premultiplied,
    )
    .map_err(engine_error)?;
    let result = engine.RecognizeAsync(&bitmap).and_then(|op| op.get());
    let _ = bitmap.Close();
    let result = result.map_err(engine_error)?;
    let mut lines = Vec::new();
    for line in &result.Lines().map_err(engine_error)? {
        let text = line.Text().map(|t| t.to_string_lossy()).unwrap_or_default();
        let mut words = Vec::new();
        if let Ok(list) = line.Words() {
            for word in &list {
                let Ok(r) = word.BoundingRect() else { continue };
                let text = word.Text().map(|t| t.to_string_lossy()).unwrap_or_default();
                words.push(RawWord { text, x: r.X, y: r.Y, w: r.Width, h: r.Height });
            }
        }
        lines.push((text, words));
    }
    Ok(lines)
}

// ---------------------------------------------------------------------------------------------------------------
// Scaling and strips (pure)
// ---------------------------------------------------------------------------------------------------------------

/// How an image is read: one scale factor for the whole image, and the source rows `[top, bottom)` of each strip.
#[derive(Debug, PartialEq)]
struct Plan {
    scale: f64,
    strips: Vec<(u32, u32)>,
}

/// Plans recognition of a `width` x `height` image for an engine that accepts at most `max` pixels per side.
/// Narrow images are enlarged 2x (when that still fits), wide ones reduced to `max`. When the scaled height does
/// not fit, the image is cut into strips that each fit, overlapping by `STRIP_OVERLAP` source rows (at most a
/// quarter of a strip), with the last strip aligned to the bottom edge.
fn plan(width: u32, height: u32, max: u32) -> Plan {
    let max = max.max(64);
    let mut scale = if width < UPSCALE_BELOW { 2.0 } else { 1.0 };
    if width as f64 * scale > max as f64 {
        scale = max as f64 / width as f64;
    }
    let rows = ((max as f64 / scale).floor() as u32).max(1);
    if height <= rows {
        return Plan { scale, strips: vec![(0, height)] };
    }
    let overlap = STRIP_OVERLAP.min(rows / 4);
    let step = (rows - overlap).max(1);
    let mut strips = Vec::new();
    let mut top = 0u32;
    loop {
        let top_now = top.min(height - rows);
        strips.push((top_now, top_now + rows));
        if top_now + rows >= height {
            break;
        }
        top += step;
    }
    Plan { scale, strips }
}

/// Scaled size of `n` source pixels, at least 1 and at most `max`.
fn scaled(n: u32, scale: f64, max: u32) -> u32 {
    ((n as f64 * scale).floor() as u32).clamp(1, max.max(1))
}

/// Resizes a BGRA image to `dw` x `dh`: an area average when shrinking, bilinear when enlarging. Alpha is set
/// opaque in the result, because captured pixels carry no meaningful alpha.
fn resize(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * 4];
    if dw == sw && dh == sh {
        out.copy_from_slice(&src[..sw * sh * 4]);
    } else if dw <= sw && dh <= sh {
        let xs: Vec<(usize, usize)> = (0..dw)
            .map(|x| {
                let a = x * sw / dw;
                (a, ((x + 1) * sw / dw).clamp(a + 1, sw))
            })
            .collect();
        for y in 0..dh {
            let y0 = y * sh / dh;
            let y1 = ((y + 1) * sh / dh).clamp(y0 + 1, sh);
            for (x, &(x0, x1)) in xs.iter().enumerate() {
                let mut acc = [0u32; 3];
                for yy in y0..y1 {
                    let row = &src[(yy * sw + x0) * 4..(yy * sw + x1) * 4];
                    for p in row.chunks_exact(4) {
                        acc[0] += p[0] as u32;
                        acc[1] += p[1] as u32;
                        acc[2] += p[2] as u32;
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                let o = (y * dw + x) * 4;
                for c in 0..3 {
                    out[o + c] = ((acc[c] + n / 2) / n) as u8;
                }
            }
        }
    } else {
        let coord = |d: usize, s: usize, n: usize| {
            let f = (((d as f32 + 0.5) * s as f32 / n as f32) - 0.5).max(0.0);
            let a = (f as usize).min(s - 1);
            (a, (a + 1).min(s - 1), f - a as f32)
        };
        let xs: Vec<(usize, usize, f32)> = (0..dw).map(|x| coord(x, sw, dw)).collect();
        for y in 0..dh {
            let (y0, y1, wy) = coord(y, sh, dh);
            for (x, &(x0, x1, wx)) in xs.iter().enumerate() {
                let o = (y * dw + x) * 4;
                for c in 0..3 {
                    let p = |xx: usize, yy: usize| src[(yy * sw + xx) * 4 + c] as f32;
                    let top = p(x0, y0) + (p(x1, y0) - p(x0, y0)) * wx;
                    let bottom = p(x0, y1) + (p(x1, y1) - p(x0, y1)) * wx;
                    out[o + c] = (top + (bottom - top) * wy).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    for px in out.chunks_exact_mut(4) {
        px[3] = 255;
    }
    out
}

/// Maps engine words from a scaled strip back to full-image pixels: divides by the strip's scale factors, adds
/// the strip's top row, and clamps to the image.
fn map_lines(raw: Vec<(String, Vec<RawWord>)>, sx: f32, sy: f32, top: u32, width: u32, height: u32) -> Vec<OcrLine> {
    let clamp = |v: f32, hi: u32| (v.max(0.0) as i64).min(hi as i64) as i32;
    raw.into_iter()
        .map(|(text, words)| OcrLine {
            text,
            words: words
                .into_iter()
                .map(|w| OcrWord {
                    text: w.text,
                    rect: RECT {
                        left: clamp((w.x / sx).floor(), width),
                        top: clamp((w.y / sy).floor() + top as f32, height),
                        right: clamp(((w.x + w.w) / sx).ceil(), width),
                        bottom: clamp(((w.y + w.h) / sy).ceil() + top as f32, height),
                    },
                })
                .collect(),
        })
        .collect()
}

/// The rectangle covering both `a` and `b`.
fn union(a: RECT, b: RECT) -> RECT {
    RECT { left: a.left.min(b.left), top: a.top.min(b.top), right: a.right.max(b.right), bottom: a.bottom.max(b.bottom) }
}

/// The rectangle covering all of a line's words, or `None` for a line without words.
fn line_rect(line: &OcrLine) -> Option<RECT> {
    line.words.iter().map(|w| w.rect).reduce(union)
}

/// One recognised strip of a long image: its source rows `[top, bottom)` and its lines in full-image pixels.
struct Strip {
    top: i32,
    bottom: i32,
    lines: Vec<OcrLine>,
}

/// Merges strips into one result. Each overlap between neighbouring strips is split at its middle row, and a
/// line belongs to the strip on the side of that row where its vertical centre falls, so a line read twice in an
/// overlap is kept once, from the strip where it is furthest from a cut edge. As a second guard, a line whose
/// text matches an already kept line it vertically overlaps is dropped.
fn merge_strips(strips: Vec<Strip>) -> Vec<OcrLine> {
    let bounds: Vec<(i32, i32)> = strips.iter().map(|s| (s.top, s.bottom)).collect();
    let mut out: Vec<(OcrLine, RECT)> = Vec::new();
    for (i, strip) in strips.into_iter().enumerate() {
        let lo = if i == 0 { i32::MIN } else { (strip.top + bounds[i - 1].1) / 2 };
        let hi = bounds.get(i + 1).map_or(i32::MAX, |next| (next.0 + strip.bottom) / 2);
        for line in strip.lines {
            let Some(r) = line_rect(&line) else { continue };
            let centre = (r.top + r.bottom) / 2;
            if centre < lo || centre >= hi {
                continue;
            }
            let key = normalise(&line.text);
            let duplicate = out.iter().rev().take(40).any(|(kept, kr)| {
                kr.top < r.bottom && r.top < kr.bottom && normalise(&kept.text) == key
            });
            if !duplicate {
                out.push((line, r));
            }
        }
    }
    out.into_iter().map(|(line, _)| line).collect()
}

fn normalise(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

// ---------------------------------------------------------------------------------------------------------------
// Recognition
// ---------------------------------------------------------------------------------------------------------------

/// Reads the text in a BGRA image (`width` x `height`, 4 bytes per pixel, top row first). Returns the lines in
/// reading order with word rectangles in image pixels. An image without text gives an empty list. Fails with a
/// plain message when no OCR language is installed or the engine cannot read the image.
pub fn recognize(bgra: &[u8], width: u32, height: u32) -> Result<Vec<OcrLine>, String> {
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let (w, h) = (width as usize, height as usize);
    let needed = w.checked_mul(h).and_then(|n| n.checked_mul(4));
    if needed.is_none_or(|n| bgra.len() < n) {
        return Err("The text could not be read: the image data is incomplete.".to_string());
    }
    let _apartment = Apartment::enter();
    let engine = engine()?;
    let max = wocr::OcrEngine::MaxImageDimension().unwrap_or(2600).max(64);
    let plan = plan(width, height, max);
    let out_w = scaled(width, plan.scale, max);
    let mut strips = Vec::with_capacity(plan.strips.len());
    for &(top, bottom) in &plan.strips {
        let rows = bottom - top;
        let out_h = scaled(rows, plan.scale, max);
        let src = &bgra[top as usize * w * 4..bottom as usize * w * 4];
        let pixels = resize(src, w, rows as usize, out_w as usize, out_h as usize);
        let raw = recognize_bitmap(&engine, &pixels, out_w, out_h)?;
        let (sx, sy) = (out_w as f32 / width as f32, out_h as f32 / rows as f32);
        strips.push(Strip {
            top: top as i32,
            bottom: bottom as i32,
            lines: map_lines(raw, sx, sy, top, width, height),
        });
    }
    Ok(merge_strips(strips))
}

/// Decodes a PNG or JPEG file to opaque BGRA, honouring EXIF orientation. Transparent areas become white.
fn decode_file(path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let unreadable = |_: windows::core::Error| format!("The text could not be read: {name} is not an image Windows can open.");
    let bytes = std::fs::read(path).map_err(|e| format!("The text could not be read: {name} could not be opened ({e})."))?;
    let writer = DataWriter::new().map_err(unreadable)?;
    writer.WriteBytes(&bytes).map_err(unreadable)?;
    let buffer = writer.DetachBuffer().map_err(unreadable)?;
    drop(bytes);
    let stream = InMemoryRandomAccessStream::new().map_err(unreadable)?;
    stream.WriteAsync(&buffer).and_then(|op| op.get()).map_err(unreadable)?;
    stream.Seek(0).map_err(unreadable)?;
    let decoder = BitmapDecoder::CreateAsync(&stream).and_then(|op| op.get()).map_err(unreadable)?;
    let width = decoder.OrientedPixelWidth().map_err(unreadable)?;
    let height = decoder.OrientedPixelHeight().map_err(unreadable)?;
    if width as u64 * height as u64 > MAX_PIXELS {
        return Err(format!("The text could not be read: {name} is larger than 200 megapixels."));
    }
    let transform = BitmapTransform::new().map_err(unreadable)?;
    let provider = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )
        .and_then(|op| op.get())
        .map_err(unreadable)?;
    let data = provider.DetachPixelData().map_err(unreadable)?;
    let mut pixels = data.to_vec();
    let _ = stream.Close();
    if pixels.len() < width as usize * height as usize * 4 {
        return Err(format!("The text could not be read: {name} decoded to an unexpected size."));
    }
    for px in pixels.chunks_exact_mut(4) {
        let clear = 255 - px[3];
        for c in &mut px[..3] {
            *c = c.saturating_add(clear);
        }
        px[3] = 255;
    }
    Ok((pixels, width, height))
}

/// Reads the text in a PNG or JPEG file, as `recognize` does for pixels. Files over 200 megapixels are refused.
pub fn recognize_file(path: &Path) -> Result<Vec<OcrLine>, String> {
    let _apartment = Apartment::enter();
    let (pixels, width, height) = decode_file(path)?;
    recognize(&pixels, width, height)
}

/// All recognised text, one line per row, rows separated by "\r\n" (ready for the clipboard).
pub fn text_of(lines: &[OcrLine]) -> String {
    lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\r\n")
}

// ---------------------------------------------------------------------------------------------------------------
// Sensitive text (pure)
// ---------------------------------------------------------------------------------------------------------------

/// Finds private details in recognised lines: email addresses, phone numbers, payment card numbers, IBANs, IPv4
/// addresses, API keys, long random tokens and JWTs. Each match carries the rectangle of the words it spans.
/// A match never spans two lines. Where matches overlap, the more specific kind wins (a JWT over a token, an IBAN
/// over the digits inside it).
pub fn sensitive(lines: &[OcrLine]) -> Vec<Sensitive> {
    let mut out = Vec::new();
    for line in lines {
        let mut chars: Vec<char> = Vec::new();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for word in &line.words {
            if !chars.is_empty() {
                chars.push(' ');
            }
            let start = chars.len();
            chars.extend(word.text.chars());
            spans.push((start, chars.len()));
        }
        for (kind, s, e) in find_all(&chars) {
            let rect = line
                .words
                .iter()
                .zip(&spans)
                .filter(|(_, &(ws, we))| ws < e && s < we)
                .map(|(w, _)| w.rect)
                .reduce(union);
            if let Some(rect) = rect {
                out.push(Sensitive { kind, text: chars[s..e].iter().collect(), rect });
            }
        }
    }
    out
}

/// Every match in `chars` as `(kind, start, end)` character ranges, without overlaps, in text order.
fn find_all(chars: &[char]) -> Vec<(&'static str, usize, usize)> {
    let mut found: Vec<(&'static str, usize, usize)> = Vec::new();
    let mut add = |list: Vec<(&'static str, usize, usize)>| {
        for m in list {
            if !found.iter().any(|f| f.1 < m.2 && m.1 < f.2) {
                found.push(m);
            }
        }
    };
    let (prefixed, generic) = find_keys(chars);
    add(find_jwts(chars));
    add(prefixed);
    add(find_emails(chars));
    add(find_ibans(chars));
    add(find_numbers(chars));
    add(generic);
    found.sort_by_key(|m| m.1);
    found
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Maximal runs of characters accepted by `keep`, as `[start, end)` ranges.
fn runs(chars: &[char], keep: impl Fn(char) -> bool) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if keep(chars[i]) {
            let s = i;
            while i < chars.len() && keep(chars[i]) {
                i += 1;
            }
            out.push((s, i));
        } else {
            i += 1;
        }
    }
    out
}

/// JSON Web Tokens: three base64url parts joined by dots, the first starting with `eyJ` (an encoded `{"`).
fn find_jwts(chars: &[char]) -> Vec<(&'static str, usize, usize)> {
    runs(chars, |c| is_token_char(c) || c == '.')
        .into_iter()
        .filter_map(|(s, mut e)| {
            while e > s && chars[e - 1] == '.' {
                e -= 1;
            }
            let text: String = chars[s..e].iter().collect();
            is_jwt(&text).then_some((KIND_JWT, s, e))
        })
        .collect()
}

fn is_jwt(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts[0].starts_with("eyJ")
        && parts[0].len() >= 10
        && parts[1].len() >= 10
        && parts[2].len() >= 10
        && parts.iter().all(|p| p.chars().all(is_token_char))
}

/// Known API key formats, and long random-looking tokens. Returns `(prefixed, generic)` so callers can rank them
/// separately.
#[allow(clippy::type_complexity)]
fn find_keys(chars: &[char]) -> (Vec<(&'static str, usize, usize)>, Vec<(&'static str, usize, usize)>) {
    let (mut prefixed, mut generic) = (Vec::new(), Vec::new());
    for (s, e) in runs(chars, is_token_char) {
        let token: String = chars[s..e].iter().collect();
        if is_prefixed_key(&token) {
            prefixed.push((KIND_KEY, s, e));
        } else if is_random_token(&token) {
            generic.push((KIND_KEY, s, e));
        }
    }
    (prefixed, generic)
}

/// Keys with a published prefix: OpenAI and Anthropic (`sk-`), Stripe (`sk_live_`, `sk_test_`, `rk_live_`),
/// GitHub (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`), Slack (`xoxb-`, `xoxp-`, `xoxa-`, `xoxs-`),
/// AWS access key IDs (`AKIA`, `ASIA`) and Google API keys (`AIza`).
fn is_prefixed_key(t: &str) -> bool {
    let rest_ok = |prefix: &str, min: usize| {
        t.strip_prefix(prefix).is_some_and(|r| r.len() >= min && r.chars().any(|c| c.is_ascii_alphanumeric()))
    };
    if ["sk_live_", "sk_test_", "rk_live_"].iter().any(|p| rest_ok(p, 16)) {
        return true;
    }
    if ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"].iter().any(|p| rest_ok(p, 20)) {
        return true;
    }
    if ["xoxb-", "xoxp-", "xoxa-", "xoxs-"].iter().any(|p| rest_ok(p, 10) && t.chars().any(|c| c.is_ascii_digit())) {
        return true;
    }
    if rest_ok("sk-", 20) {
        return true;
    }
    if (t.starts_with("AKIA") || t.starts_with("ASIA"))
        && t.len() == 20
        && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return true;
    }
    t.starts_with("AIza") && (35..=40).contains(&t.len())
}

/// A token of 24 or more characters that mixes letters and digits and looks random: at least 4 letters and 2
/// digits, at most 3 `_` or `-` (names and slugs use more), and at least 3.6 bits of entropy per character.
fn is_random_token(t: &str) -> bool {
    if t.len() < 24 {
        return false;
    }
    let letters = t.chars().filter(|c| c.is_ascii_alphabetic()).count();
    let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
    let separators = t.chars().filter(|&c| c == '_' || c == '-').count();
    letters >= 4 && digits >= 2 && separators <= 3 && entropy(t) >= 3.6
}

/// Shannon entropy of `s` in bits per character.
fn entropy(s: &str) -> f64 {
    let mut counts: HashMap<char, usize> = HashMap::new();
    for c in s.chars() {
        *counts.entry(c).or_default() += 1;
    }
    let n = s.chars().count() as f64;
    counts.values().map(|&k| -(k as f64 / n) * (k as f64 / n).log2()).sum()
}

/// Email addresses: a local part, `@`, and a domain with at least one dot and an alphabetic top-level domain of
/// two or more letters.
fn find_emails(chars: &[char]) -> Vec<(&'static str, usize, usize)> {
    let local = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
    let domain = |c: char| c.is_alphanumeric() || c == '.' || c == '-';
    let mut out = Vec::new();
    for at in (0..chars.len()).filter(|&i| chars[i] == '@') {
        let mut s = at;
        while s > 0 && local(chars[s - 1]) {
            s -= 1;
        }
        while s < at && chars[s] == '.' {
            s += 1;
        }
        let mut e = at + 1;
        while e < chars.len() && domain(chars[e]) {
            e += 1;
        }
        while e > at + 1 && (chars[e - 1] == '.' || chars[e - 1] == '-') {
            e -= 1;
        }
        if s == at || e <= at + 1 {
            continue;
        }
        let local_part: String = chars[s..at].iter().collect();
        let domain_part: String = chars[at + 1..e].iter().collect();
        let labels: Vec<&str> = domain_part.split('.').collect();
        let tld = labels.last().copied().unwrap_or("");
        let ok = !local_part.contains("..")
            && labels.len() >= 2
            && labels.iter().all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-'))
            && tld.chars().count() >= 2
            && tld.chars().all(char::is_alphabetic);
        if ok {
            out.push((KIND_EMAIL, s, e));
        }
    }
    out
}

/// IBANs: a country code, two check digits and 11 to 30 letters or digits, written compact or in groups of four,
/// with a valid ISO 13616 mod-97 checksum.
fn find_ibans(chars: &[char]) -> Vec<(&'static str, usize, usize)> {
    let upper_alnum = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= chars.len() {
        let starts = (i == 0 || !chars[i - 1].is_alphanumeric())
            && chars[i].is_ascii_uppercase()
            && chars[i + 1].is_ascii_uppercase()
            && chars[i + 2].is_ascii_digit()
            && chars[i + 3].is_ascii_digit();
        if !starts {
            i += 1;
            continue;
        }
        // Tokens of upper-case letters and digits separated by single spaces, as (start, end).
        let mut tokens: Vec<(usize, usize)> = Vec::new();
        let mut p = i;
        loop {
            let s = p;
            while p < chars.len() && upper_alnum(chars[p]) {
                p += 1;
            }
            if p == s || (p < chars.len() && chars[p].is_alphanumeric()) {
                break;
            }
            let len = p - s;
            let grouped = tokens.is_empty() && len == 4 || !tokens.is_empty() && len <= 4;
            tokens.push((s, p));
            if !grouped || tokens.iter().map(|t| t.1 - t.0).sum::<usize>() >= 34 {
                break;
            }
            if p + 1 < chars.len() && chars[p] == ' ' && upper_alnum(chars[p + 1]) {
                p += 1;
            } else {
                break;
            }
        }
        let mut matched = None;
        for n in (1..=tokens.len()).rev() {
            let compact: String = tokens[..n].iter().flat_map(|&(s, e)| chars[s..e].iter()).collect();
            if (15..=34).contains(&compact.len()) && iban_valid(&compact) {
                matched = Some(tokens[n - 1].1);
                break;
            }
        }
        match matched {
            Some(e) => {
                out.push((KIND_IBAN, i, e));
                i = e;
            }
            None => i += 1,
        }
    }
    out
}

/// ISO 13616 check: move the first four characters to the end, turn letters into numbers (A = 10) and require
/// the result modulo 97 to be 1.
fn iban_valid(s: &str) -> bool {
    if s.len() < 5 || !s.is_ascii() {
        return false;
    }
    let mut rem: u32 = 0;
    for c in s[4..].chars().chain(s[..4].chars()) {
        let v = match c {
            '0'..='9' => c as u32 - '0' as u32,
            'A'..='Z' => c as u32 - 'A' as u32 + 10,
            _ => return false,
        };
        rem = if v >= 10 { (rem * 100 + v) % 97 } else { (rem * 10 + v) % 97 };
    }
    rem == 1
}

/// Luhn checksum over the digits of `digits` (non-digits are ignored).
fn luhn(digits: &str) -> bool {
    let ds: Vec<u32> = digits.chars().filter_map(|c| c.to_digit(10)).collect();
    if ds.is_empty() {
        return false;
    }
    let sum: u32 = ds
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| if i % 2 == 1 { if d * 2 > 9 { d * 2 - 9 } else { d * 2 } } else { d })
        .sum();
    sum % 10 == 0
}

/// Runs of digits with light punctuation, classified as an IPv4 address, a card number or a phone number.
fn find_numbers(chars: &[char]) -> Vec<(&'static str, usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let prev_ok = i == 0 || !(chars[i - 1].is_alphanumeric() || ".-_@".contains(chars[i - 1]));
        if !(prev_ok && (c.is_ascii_digit() || c == '+' || c == '(')) {
            i += 1;
            continue;
        }
        // Optional "+" and "(" before the first digit.
        let mut p = i;
        if p < chars.len() && chars[p] == '+' {
            p += 1;
        }
        if p < chars.len() && chars[p] == '(' {
            p += 1;
        }
        if p >= chars.len() || !chars[p].is_ascii_digit() {
            i += 1;
            continue;
        }
        let mut end = p;
        loop {
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            // Up to two separator characters (at most one space) followed by a digit continue the run.
            let mut q = end;
            let mut spaces = 0;
            while q < chars.len() && q - end < 2 && " -.()".contains(chars[q]) {
                spaces += (chars[q] == ' ') as usize;
                q += 1;
            }
            if q > end && spaces <= 1 && q < chars.len() && chars[q].is_ascii_digit() {
                end = q;
            } else {
                break;
            }
        }
        let next = chars.get(end).copied();
        if next.is_some_and(|n| n.is_alphanumeric() || n == '@') {
            i = end;
            continue;
        }
        let text: String = chars[i..end].iter().collect();
        if let Some(kind) = classify_number(&text, next) {
            out.push((kind, i, end));
        }
        i = end.max(i + 1);
    }
    out
}

/// Decides what a digit run is. `next` is the character right after the run, if any.
fn classify_number(text: &str, next: Option<char>) -> Option<&'static str> {
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    let groups: Vec<&str> = text.split(|c: char| !c.is_ascii_digit()).filter(|g| !g.is_empty()).collect();
    let seps: String = text.chars().filter(|c| !c.is_ascii_digit()).collect();
    let n = digits.len();
    let plus = text.starts_with('+');
    if !seps.is_empty() && seps.chars().all(|c| c == '.') {
        let is_ip = groups.len() == 4
            && seps.len() == 3
            && groups.iter().all(|g| g.len() <= 3 && g.parse::<u32>().is_ok_and(|v| v <= 255));
        if is_ip {
            return Some(KIND_IP);
        }
        // Dotted phone numbers such as 555.123.4567; version numbers have 1-digit or long groups.
        let phone = (9..=12).contains(&n) && groups.len() >= 3 && groups.iter().all(|g| (2..=4).contains(&g.len()));
        return (phone && next != Some(':')).then_some(KIND_PHONE);
    }
    let card_seps = seps.chars().all(|c| c == ' ' || c == '-');
    if card_seps
        && (13..=19).contains(&n)
        && luhn(&digits)
        && (groups.len() == 1 || groups.iter().all(|g| (3..=6).contains(&g.len())))
    {
        return Some(KIND_CARD);
    }
    if !(9..=15).contains(&n) || next == Some(':') {
        return None;
    }
    // A date such as 2024-01-15 followed by an hour is not a phone number.
    if groups.len() >= 3 && groups[0].len() == 4 && (groups[0].starts_with("19") || groups[0].starts_with("20"))
        && groups[1].len() <= 2
    {
        return None;
    }
    if groups.iter().filter(|g| g.len() == 1).count() > 1 {
        return None;
    }
    let phone = if plus {
        groups[0].len() <= 3 || groups.len() == 1
    } else if groups.len() >= 2 {
        n <= 12 && groups.iter().all(|g| g.len() <= 10)
    } else {
        n == 10 || (n == 11 && (digits.starts_with('0') || digits.starts_with('1')))
    };
    phone.then_some(KIND_PHONE)
}

// ---------------------------------------------------------------------------------------------------------------
// Search index
// ---------------------------------------------------------------------------------------------------------------

/// One indexed file. `modified` (nanoseconds since 1970) and `size` identify the version that was read, so a
/// changed file is read again.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    modified: u64,
    size: u64,
    text: String,
    #[serde(skip)]
    lower: String,
}

#[derive(Serialize)]
struct IndexOut<'a> {
    version: u32,
    entries: Vec<&'a Entry>,
}

#[derive(Deserialize)]
struct IndexIn {
    #[serde(default)]
    entries: Vec<Entry>,
}

/// The in-memory index, keyed by `key(path)`.
#[derive(Default)]
struct Index {
    map: HashMap<String, Entry>,
}

/// Index key for a path: separators unified and case folded, since Windows paths are case-insensitive.
fn key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

/// The (modified, size) stamp of a file, or `None` when it cannot be read.
fn stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() as u64;
    Some((modified, meta.len()))
}

/// Only PNG and JPEG files are indexed.
fn indexable(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["png", "jpg", "jpeg"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

impl Index {
    /// Loads an index file. A missing or damaged file gives an empty index (it is rebuilt as files are read).
    fn load(path: &Path) -> Index {
        let mut index = Index::default();
        let Ok(bytes) = std::fs::read(path) else { return index };
        let Ok(file) = serde_json::from_slice::<IndexIn>(&bytes) else { return index };
        for entry in file.entries {
            index.insert(entry.path, (entry.modified, entry.size), entry.text);
        }
        index
    }

    /// The index as JSON bytes.
    fn to_json(&self) -> Result<Vec<u8>, String> {
        let file = IndexOut { version: 1, entries: self.map.values().collect() };
        serde_json::to_vec(&file).map_err(|e| format!("The text index could not be saved: {e}."))
    }

    /// True when `path` is indexed for exactly the version with this stamp.
    fn fresh(&self, path: &Path, stamp: (u64, u64)) -> bool {
        self.map.get(&key(path)).is_some_and(|e| (e.modified, e.size) == stamp)
    }

    /// Adds or replaces a file's text, keeping at most `MAX_TEXT_CHARS` characters and at most `MAX_ENTRIES`
    /// files (the files with the oldest modified time are dropped).
    fn insert(&mut self, path: PathBuf, stamp: (u64, u64), text: String) {
        let text = match text.char_indices().nth(MAX_TEXT_CHARS) {
            Some((cut, _)) => text[..cut].to_string(),
            None => text,
        };
        let lower = text.to_lowercase();
        let entry = Entry { path, modified: stamp.0, size: stamp.1, text, lower };
        self.map.insert(key(&entry.path), entry);
        if self.map.len() > MAX_ENTRIES {
            let mut ages: Vec<(u64, String)> = self.map.iter().map(|(k, e)| (e.modified, k.clone())).collect();
            ages.sort();
            for (_, k) in ages.into_iter().take(self.map.len() - MAX_ENTRIES) {
                self.map.remove(&k);
            }
        }
    }

    /// Paths whose text contains `query`, ignoring case. An empty query matches nothing.
    fn search(&self, query: &str) -> HashSet<PathBuf> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return HashSet::new();
        }
        self.map.values().filter(|e| e.lower.contains(&q)).map(|e| e.path.clone()).collect()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn index_path() -> PathBuf {
    crate::settings::config_dir().join("ocr-index.json")
}

/// The process-wide index, loaded from disk on first use.
fn index() -> &'static Mutex<Index> {
    static INDEX: OnceLock<Mutex<Index>> = OnceLock::new();
    INDEX.get_or_init(|| Mutex::new(Index::load(&index_path())))
}

/// Writes the index to disk atomically. Saves are serialised so two writers never share the temporary file.
fn save_index() {
    static SAVING: Mutex<()> = Mutex::new(());
    let _one = lock(&SAVING);
    let Ok(bytes) = lock(index()).to_json() else { return };
    let path = index_path();
    if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
        let _ = crate::save::write_atomic(dir, &name.to_string_lossy(), &bytes);
    }
}

/// Work waiting for the worker. `keys` holds every path that is queued or being read, for de-duplication and so
/// `forget` can cancel it.
struct Queue {
    pending: Vec<PathBuf>,
    keys: std::collections::BTreeSet<String>,
    running: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { pending: Vec::new(), keys: std::collections::BTreeSet::new(), running: false });

/// Queues PNG and JPEG files for text indexing and returns at once. One worker thread at below-normal priority
/// reads them one at a time, newest file first, skipping files already indexed at their current version and
/// files over 200 megapixels. Paths already queued are not added twice. Calling it again while the worker runs
/// adds to the same queue.
pub fn index_in_background(paths: Vec<PathBuf>) {
    let mut q = lock(&QUEUE);
    for path in paths {
        if indexable(&path) && q.keys.insert(key(&path)) {
            q.pending.push(path);
        }
    }
    if q.pending.is_empty() || q.running {
        return;
    }
    q.running = true;
    let spawned = std::thread::Builder::new().name("kelvra-ocr-index".into()).spawn(worker);
    if spawned.is_err() {
        q.running = false;
    }
}

/// The indexing worker: drains the queue newest first, then exits.
fn worker() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let _apartment = Apartment::enter();
    let mut todo: Vec<(PathBuf, (u64, u64))> = Vec::new();
    let mut unsaved = 0usize;
    loop {
        let incoming = std::mem::take(&mut lock(&QUEUE).pending);
        for path in incoming {
            match stamp(&path) {
                Some(st) if st.1 > 0 && !lock(index()).fresh(&path, st) => todo.push((path, st)),
                _ => {
                    lock(&QUEUE).keys.remove(&key(&path));
                }
            }
        }
        let Some(newest) = todo.iter().enumerate().max_by_key(|(_, t)| t.1 .0).map(|(i, _)| i) else {
            if unsaved > 0 {
                save_index();
                unsaved = 0;
            }
            let mut q = lock(&QUEUE);
            if q.pending.is_empty() {
                q.running = false;
                return;
            }
            continue;
        };
        let (path, st) = todo.swap_remove(newest);
        if !lock(&QUEUE).keys.contains(&key(&path)) {
            continue; // forgotten while queued
        }
        let text = match recognize_file(&path) {
            Ok(lines) => text_of(&lines),
            Err(e) if e == NO_LANGUAGE => {
                // Nothing can be read until a language is installed; drop the queue rather than mark files read.
                if unsaved > 0 {
                    save_index();
                }
                let mut q = lock(&QUEUE);
                q.pending.clear();
                q.keys.clear();
                q.running = false;
                return;
            }
            // Unreadable or oversized files are recorded empty so they are not retried until they change.
            Err(_) => String::new(),
        };
        if lock(&QUEUE).keys.remove(&key(&path)) {
            lock(index()).insert(path, st, text);
            unsaved += 1;
        }
        if unsaved >= SAVE_EVERY {
            save_index();
            unsaved = 0;
        }
    }
}

/// Indexed files whose text contains `query`, ignoring case. Answers from memory.
pub fn search(query: &str) -> HashSet<PathBuf> {
    lock(index()).search(query)
}

/// The indexed text of `path`, if it has been read at its current version.
pub fn cached_text(path: &Path) -> Option<String> {
    let st = stamp(path)?;
    let index = lock(index());
    index.map.get(&key(path)).filter(|e| (e.modified, e.size) == st).map(|e| e.text.clone())
}

/// Removes `path` from the index and from the queue (for a deleted or moved capture).
pub fn forget(path: &Path) {
    let k = key(path);
    {
        let mut q = lock(&QUEUE);
        q.keys.remove(&k);
        q.pending.retain(|p| key(p) != k);
    }
    let removed = lock(index()).map.remove(&k).is_some();
    if removed {
        save_index();
    }
}

/// True while the indexing worker has files to read.
pub fn indexing() -> bool {
    lock(&QUEUE).running
}

// ---------------------------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(&'static str, String)> {
        let chars: Vec<char> = text.chars().collect();
        find_all(&chars).into_iter().map(|(k, s, e)| (k, chars[s..e].iter().collect())).collect()
    }

    fn only(text: &str, kind: &'static str, matched: &str) {
        assert_eq!(kinds(text), vec![(kind, matched.to_string())], "input: {text}");
    }

    fn none(text: &str) {
        assert!(kinds(text).is_empty(), "input: {text} gave {:?}", kinds(text));
    }

    #[test]
    fn emails() {
        only("Contact arjun.test@example.com today", KIND_EMAIL, "arjun.test@example.com");
        only("mail: a+b_c@mail.co.uk.", KIND_EMAIL, "a+b_c@mail.co.uk");
        none("user@localhost");
        none("a@b.c");
        none("@handle says hi");
        none("x@-bad.com");
    }

    #[test]
    fn luhn_check() {
        assert!(luhn("4111111111111111"));
        assert!(luhn("378282246310005"));
        assert!(luhn("5555 5555 5555 4444"));
        assert!(!luhn("4111111111111112"));
        assert!(!luhn(""));
    }

    #[test]
    fn cards() {
        only("Card 4111 1111 1111 1111 exp", KIND_CARD, "4111 1111 1111 1111");
        only("4111-1111-1111-1111", KIND_CARD, "4111-1111-1111-1111");
        only("Amex 3782 822463 10005", KIND_CARD, "3782 822463 10005");
        only("pan 4111111111111111", KIND_CARD, "4111111111111111");
        none("4111 1111 1111 1112");
        none("ref 1234 5678 9012 3456");
    }

    #[test]
    fn phones() {
        only("Call +1 (555) 123-4567 now", KIND_PHONE, "+1 (555) 123-4567");
        only("+91 98765 43210", KIND_PHONE, "+91 98765 43210");
        only("+447911123456", KIND_PHONE, "+447911123456");
        only("(555) 123-4567", KIND_PHONE, "(555) 123-4567");
        only("020 7946 0958", KIND_PHONE, "020 7946 0958");
        only("555.123.4567", KIND_PHONE, "555.123.4567");
        only("mobile 9876543210", KIND_PHONE, "9876543210");
        none("Order 123456789");
        none("2024-01-15 10:30");
        none("123-45-678");
        none("build 10.0.22631.4890");
        none("1,234,567,890");
        none("v1234567890");
    }

    #[test]
    fn ips() {
        only("host 192.168.1.25 up", KIND_IP, "192.168.1.25");
        only("http://10.0.0.1:8080/", KIND_IP, "10.0.0.1");
        none("999.1.1.1");
        none("1.2.3");
    }

    #[test]
    fn ibans() {
        assert!(iban_valid("DE89370400440532013000"));
        assert!(!iban_valid("DE89370400440532013001"));
        only("IBAN DE89 3704 0044 0532 0130 00 BIC", KIND_IBAN, "DE89 3704 0044 0532 0130 00");
        only("GB82WEST12345698765432", KIND_IBAN, "GB82WEST12345698765432");
        only("GB82 WEST 1234 5698 7654 32", KIND_IBAN, "GB82 WEST 1234 5698 7654 32");
        none("DE89 3704 0044 0532 0130 01");
        none("AB12 short");
    }

    #[test]
    fn keys() {
        only("OPENAI_API_KEY=sk-proj-abcDEF1234567890ghijKL", KIND_KEY, "sk-proj-abcDEF1234567890ghijKL");
        only("sk_live_51HxYzAbCdEfGhIjKl", KIND_KEY, "sk_live_51HxYzAbCdEfGhIjKl");
        only("token ghp_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8", KIND_KEY, "ghp_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        only("gho_16C7e42F292c6912E7710c838347Ae178B4a", KIND_KEY, "gho_16C7e42F292c6912E7710c838347Ae178B4a");
        only("github_pat_11ABCDEFG0123456789_abcdef", KIND_KEY, "github_pat_11ABCDEFG0123456789_abcdef");
        only("xoxb-123456789012-abcdefABCDEF", KIND_KEY, "xoxb-123456789012-abcdefABCDEF");
        only("xoxp-2222-3333-abcdef", KIND_KEY, "xoxp-2222-3333-abcdef");
        only("aws AKIAIOSFODNN7EXAMPLE", KIND_KEY, "AKIAIOSFODNN7EXAMPLE");
        let google = format!("AIza{}", "SyA1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q");
        only(&google, KIND_KEY, &google);
        only("secret AbC9xYz2QwErTy7UiOp3AsDf", KIND_KEY, "AbC9xYz2QwErTy7UiOp3AsDf");
        none("sk-short");
        none("AKIAshort");
        none("internationalization2024");
        none("screenshot_2024_01_15_103045");
        none("aaaaaaaaaaaaaaaaaaaaaaaa1234");
        none("averyveryverylongwordwithoutdigits");
    }

    #[test]
    fn jwts() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.abcDEF123_-xyz789";
        only(&format!("Bearer {jwt}."), KIND_JWT, jwt);
        none("eyJhbGciOiJIUzI1NiJ9.short");
        none("example.com.au");
    }

    fn word(text: &str, l: i32, t: i32, r: i32, b: i32) -> OcrWord {
        OcrWord { text: text.into(), rect: RECT { left: l, top: t, right: r, bottom: b } }
    }

    fn line(words: Vec<OcrWord>) -> OcrLine {
        OcrLine { text: words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" "), words }
    }

    #[test]
    fn sensitive_merges_word_rects() {
        let lines = vec![line(vec![
            word("Card", 0, 10, 40, 30),
            word("4111", 50, 10, 90, 30),
            word("1111", 100, 11, 140, 31),
            word("1111", 150, 10, 190, 30),
            word("1111", 200, 9, 240, 30),
            word("ok", 250, 10, 270, 30),
        ])];
        let found = sensitive(&lines);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, KIND_CARD);
        assert_eq!(found[0].text, "4111 1111 1111 1111");
        let r = found[0].rect;
        assert_eq!((r.left, r.top, r.right, r.bottom), (50, 9, 240, 31));
    }

    #[test]
    fn plans() {
        assert_eq!(plan(1000, 500, 2600), Plan { scale: 1.0, strips: vec![(0, 500)] });
        assert_eq!(plan(600, 400, 2600), Plan { scale: 2.0, strips: vec![(0, 400)] });
        let wide = plan(5200, 1000, 2600);
        assert_eq!(wide.scale, 0.5);
        assert_eq!(wide.strips, vec![(0, 1000)]);
        let long = plan(1200, 9000, 2600);
        assert_eq!(long.scale, 1.0);
        assert_eq!(long.strips.first(), Some(&(0, 2600)));
        assert_eq!(long.strips.last().map(|s| s.1), Some(9000));
        for pair in long.strips.windows(2) {
            assert!(pair[1].0 < pair[0].1, "strips must overlap: {:?}", long.strips);
            assert!(pair[0].1 - pair[1].0 >= 300);
        }
        assert!(long.strips.iter().all(|s| s.1 - s.0 <= 2600));
        // A narrow, long image is enlarged, so each strip holds half as many source rows.
        let narrow = plan(400, 3000, 2600);
        assert_eq!(narrow.scale, 2.0);
        assert!(narrow.strips.iter().all(|s| s.1 - s.0 <= 1300));
        assert_eq!(narrow.strips.last().map(|s| s.1), Some(3000));
    }

    #[test]
    fn resize_scales() {
        let src: Vec<u8> = [10u8, 20, 30, 0].repeat(4 * 4);
        let down = resize(&src, 4, 4, 2, 2);
        assert_eq!(down.len(), 16);
        assert_eq!(&down[..4], &[10, 20, 30, 255]);
        let up = resize(&src, 4, 4, 8, 8);
        assert_eq!(up.len(), 8 * 8 * 4);
        assert!(up.chunks_exact(4).all(|p| p == [10, 20, 30, 255]));
    }

    #[test]
    fn map_lines_divides_and_offsets() {
        let raw = vec![("Hi".to_string(), vec![RawWord { text: "Hi".into(), x: 20.0, y: 10.0, w: 40.0, h: 20.0 }])];
        let lines = map_lines(raw, 2.0, 2.0, 1000, 500, 5000);
        let r = lines[0].words[0].rect;
        assert_eq!((r.left, r.top, r.right, r.bottom), (10, 1005, 30, 1015));
    }

    #[test]
    fn strips_merge_without_duplicates() {
        let l = |text: &str, top: i32| line(vec![word(text, 10, top, 200, top + 20)]);
        let strips = vec![
            Strip { top: 0, bottom: 1000, lines: vec![l("first", 10), l("overlap low", 750), l("overlap high", 900), l("cut", 990)] },
            Strip { top: 700, bottom: 1700, lines: vec![l("overlap low", 751), l("overlap high", 900), l("cut", 988), l("second", 1500)] },
        ];
        let merged: Vec<String> = merge_strips(strips).into_iter().map(|l| l.text).collect();
        assert_eq!(merged, vec!["first", "overlap low", "overlap high", "cut", "second"]);
        // Different text in the overlap is kept from each side.
        let strips = vec![
            Strip { top: 0, bottom: 1000, lines: vec![l("alpha", 760)] },
            Strip { top: 700, bottom: 1700, lines: vec![l("beta", 900)] },
        ];
        assert_eq!(merge_strips(strips).len(), 2);
    }

    #[test]
    fn index_round_trip_and_staleness() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("ocr-test-index");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("Shot One.png");
        std::fs::write(&shot, b"first version").unwrap();
        let st = stamp(&shot).unwrap();

        let mut index = Index::default();
        index.insert(shot.clone(), st, "Hello World invoice 42".into());
        index.insert(dir.join("other.png"), (1, 1), "Nothing here".into());
        let file = dir.join("ocr-index.json");
        crate::save::write_atomic(&dir, "ocr-index.json", &index.to_json().unwrap()).unwrap();

        let loaded = Index::load(&file);
        assert_eq!(loaded.map.len(), 2);
        assert!(loaded.fresh(&shot, st));
        assert!(loaded.fresh(&PathBuf::from(shot.to_string_lossy().to_uppercase()), st));
        assert_eq!(loaded.search("WORLD INV"), HashSet::from([shot.clone()]));
        assert!(loaded.search("  ").is_empty());
        assert!(loaded.search("absent").is_empty());

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&shot, b"second, longer version").unwrap();
        assert!(!loaded.fresh(&shot, stamp(&shot).unwrap()));

        assert!(Index::load(&dir.join("missing.json")).map.is_empty());
        std::fs::write(dir.join("bad.json"), b"{not json").unwrap();
        assert!(Index::load(&dir.join("bad.json")).map.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_caps() {
        let mut index = Index::default();
        index.insert(PathBuf::from("big.png"), (1, 1), "x".repeat(MAX_TEXT_CHARS + 500));
        assert_eq!(index.map[&key(Path::new("big.png"))].text.chars().count(), MAX_TEXT_CHARS);
        for i in 0..(MAX_ENTRIES as u64 + 10) {
            index.insert(PathBuf::from(format!("f{i}.png")), (1000 + i, 1), String::new());
        }
        assert_eq!(index.map.len(), MAX_ENTRIES);
        assert!(!index.map.contains_key("big.png"));
        assert!(!index.map.contains_key("f0.png"));
        assert!(index.map.contains_key(&format!("f{}.png", MAX_ENTRIES + 9)));
        assert!(indexable(Path::new("a.PNG")) && indexable(Path::new("b.jpeg")) && !indexable(Path::new("c.gif")));
    }

    /// Draws black Inter text lines at the given y positions onto a white BGRA image.
    fn draw(width: i32, height: i32, px: i32, lines: &[(&str, i32)]) -> Vec<u8> {
        use windows::Win32::Graphics::Gdi::{DT_NOPREFIX, DT_SINGLELINE};
        crate::gdi::load_fonts();
        let dib = crate::gdi::Dib::new(width, height).expect("dib");
        crate::gdi::fill(dib.dc, RECT { left: 0, top: 0, right: width, bottom: height }, crate::gdi::rgb(255, 255, 255));
        let font = crate::gdi::font(px, 400, false);
        for &(text, y) in lines {
            let r = RECT { left: 40, top: y, right: width - 20, bottom: y + px * 2 };
            crate::gdi::text(dib.dc, text, r, crate::gdi::rgb(0, 0, 0), font, DT_SINGLELINE | DT_NOPREFIX);
        }
        crate::gdi::delete_font(font);
        let len = (width * height * 4) as usize;
        unsafe { std::slice::from_raw_parts(dib.bits, len) }.to_vec()
    }

    fn find<'a>(lines: &'a [OcrLine], needle: &str) -> Option<&'a OcrLine> {
        lines.iter().find(|l| l.text.to_lowercase().contains(&needle.to_lowercase()))
    }

    #[test]
    fn recognizes_text_and_flags_details() {
        if !available() {
            eprintln!("skipped: no Windows OCR language installed");
            return;
        }
        let rows = [
            ("Quarterly invoice summary", 30),
            ("Contact arjun.test@example.com for help", 90),
            ("Card 4111 1111 1111 1111 on file", 150),
        ];
        for width in [1000, 640] {
            let pixels = draw(width, 220, 26, &rows);
            let lines = recognize(&pixels, width as u32, 220).expect("recognize");
            let invoice = find(&lines, "invoice").unwrap_or_else(|| panic!("no invoice line in {lines:?}"));
            let r = line_rect(invoice).unwrap();
            assert!(r.left >= 25 && r.left <= 60 && r.top >= 20 && r.bottom <= 75, "rect {r:?}");
            let found = sensitive(&lines);
            let email = found.iter().find(|s| s.kind == KIND_EMAIL).unwrap_or_else(|| panic!("{found:?} {lines:?}"));
            assert_eq!(email.text, "arjun.test@example.com");
            assert!(email.rect.top >= 80 && email.rect.bottom <= 135, "email rect {:?}", email.rect);
            let card = found.iter().find(|s| s.kind == KIND_CARD).unwrap_or_else(|| panic!("{found:?} {lines:?}"));
            assert_eq!(card.text.chars().filter(char::is_ascii_digit).count(), 16);
            assert!(card.rect.top >= 140 && card.rect.left > 60, "card rect {:?}", card.rect);
            assert!(text_of(&lines).contains("\r\n"));
        }
    }

    #[test]
    fn recognizes_long_images_in_strips() {
        if !available() {
            eprintln!("skipped: no Windows OCR language installed");
            return;
        }
        let rows = [("Top of the long page", 40), ("Middle line near a strip edge", 2440), ("Bottom of the long page", 8900)];
        let pixels = draw(1200, 9000, 30, &rows);
        let lines = recognize(&pixels, 1200, 9000).expect("recognize");
        let top = find(&lines, "top of the").unwrap_or_else(|| panic!("{lines:?}"));
        assert!(line_rect(top).unwrap().top < 100);
        let bottom = find(&lines, "bottom of the").unwrap_or_else(|| panic!("{lines:?}"));
        let br = line_rect(bottom).unwrap();
        assert!(br.top > 8850 && br.bottom <= 9000, "bottom rect {br:?}");
        let middle: Vec<&OcrLine> = lines.iter().filter(|l| l.text.to_lowercase().contains("strip edge")).collect();
        assert_eq!(middle.len(), 1, "{lines:?}");
        let mr = line_rect(middle[0]).unwrap();
        assert!(mr.top > 2400 && mr.top < 2480, "middle rect {mr:?}");
    }
}
