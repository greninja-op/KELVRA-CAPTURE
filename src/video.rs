//! Video file operations on Media Foundation: duration and size, a single decoded frame, a frame-accurate trim to a
//! new MP4 (H.264, plus AAC when the source has sound) and a looping GIF of a short range.
//!
//! Every call is blocking and runs Media Foundation on the calling thread, so the player calls these from worker
//! threads. Outputs are written to `<name>.part` first and renamed when complete; a failed export leaves nothing
//! behind.

use std::path::{Path, PathBuf};

use windows::core::{Interface, GUID, HSTRING};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};

/// The basic facts about a video file.
#[derive(Clone, Copy, Debug)]
pub struct VideoInfo {
    /// Length in seconds.
    pub duration: f64,
    /// Display width in pixels (the visible picture, without coding padding).
    pub width: u32,
    /// Display height in pixels.
    pub height: u32,
    /// Whether the file has an audio track.
    pub has_audio: bool,
}

/// The longest range `to_gif` accepts, in seconds.
pub const GIF_MAX_SECONDS: f64 = 30.0;

/// 100-nanosecond units per second, the Media Foundation time base.
const HNS: f64 = 10_000_000.0;

// Source reader pseudo stream indices and flags, as plain numbers.
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
const MEDIA_SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
const END_OF_STREAM: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
const READER_ERROR: u32 = MF_SOURCE_READERF_ERROR.0 as u32;

/// Keeps COM and Media Foundation started for the length of one call.
pub(crate) struct MfSession {
    com: bool,
}

impl MfSession {
    pub(crate) fn start() -> Result<MfSession, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // A thread already in another apartment can still use Media Foundation; it just must not uninitialize.
        let com = hr.is_ok();
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(format!("Windows video support could not start: {}", hr.message()));
        }
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            if com {
                unsafe { CoUninitialize() };
            }
            return Err(format!("Windows video support could not start: {}", e.message()));
        }
        Ok(MfSession { com })
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.com {
                CoUninitialize();
            }
        }
    }
}

fn mf_err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {}", e.message().trim_end_matches(['.', ' ', '\r', '\n']))
}

fn secs_to_hns(s: f64) -> i64 {
    (s * HNS).round() as i64
}

/// Packs a width/height or numerator/denominator pair the way Media Foundation stores it.
fn pack(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

/// An open file with the streams found in it.
struct Source {
    reader: IMFSourceReader,
    video: Option<u32>,
    audio: Option<u32>,
}

fn open_reader(path: &Path, processing: bool) -> Result<Source, String> {
    if !path.is_file() {
        return Err(format!("{} is missing. It may have been moved or deleted.", path.display()));
    }
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).map_err(mf_err("The video could not be opened"))?;
        let attrs = attrs.ok_or("The video could not be opened.")?;
        if processing {
            // Colour conversion and resizing inside the reader, so frames arrive in the format asked for.
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1).map_err(mf_err("The video could not be opened"))?;
        }
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
            .map_err(|e| format!("{} could not be opened as a video: {}", path.display(), e.message().trim_end_matches(['.', ' ', '\r', '\n'])))?;
        let mut video = None;
        let mut audio = None;
        let mut i = 0u32;
        while let Ok(t) = reader.GetNativeMediaType(i, 0) {
            let major = t.GetGUID(&MF_MT_MAJOR_TYPE).unwrap_or_default();
            if major == MFMediaType_Video && video.is_none() {
                video = Some(i);
            } else if major == MFMediaType_Audio && audio.is_none() {
                audio = Some(i);
            }
            i += 1;
        }
        let _ = reader.SetStreamSelection(ALL_STREAMS, false);
        Ok(Source { reader, video, audio })
    }
}

/// The visible picture size of a native video type: the minimum display aperture when the coded frame is padded
/// (H.264 codes 1080 lines as 1088), else the frame size.
fn display_size(t: &IMFMediaType) -> Result<(u32, u32), String> {
    unsafe {
        let (w, h) = unpack(t.GetUINT64(&MF_MT_FRAME_SIZE).map_err(|_| "The video has no picture size.".to_string())?);
        let mut blob = [0u8; 16];
        let mut len = 0u32;
        if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, Some(&mut len)).is_ok() && len == 16 {
            let cx = i32::from_le_bytes([blob[8], blob[9], blob[10], blob[11]]);
            let cy = i32::from_le_bytes([blob[12], blob[13], blob[14], blob[15]]);
            if cx > 0 && cy > 0 && cx as u32 <= w && cy as u32 <= h {
                return Ok((cx as u32, cy as u32));
            }
        }
        if w == 0 || h == 0 {
            return Err("The video has no picture size.".into());
        }
        Ok((w, h))
    }
}

fn duration_of(reader: &IMFSourceReader) -> f64 {
    unsafe {
        reader
            .GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION)
            .ok()
            .filter(|v| v.Anonymous.Anonymous.vt == VT_UI8)
            .map(|v| v.Anonymous.Anonymous.Anonymous.uhVal as f64 / HNS)
            .unwrap_or(0.0)
    }
}

fn frame_rate(t: &IMFMediaType) -> (u32, u32) {
    match unsafe { t.GetUINT64(&MF_MT_FRAME_RATE) }.map(unpack) {
        Ok((n, d)) if n > 0 && d > 0 => (n, d),
        _ => (30, 1),
    }
}

/// Duration, display size and whether there is sound.
pub fn info(path: &Path) -> Result<VideoInfo, String> {
    let _mf = MfSession::start()?;
    let src = open_reader(path, false)?;
    let vi = src.video.ok_or("This file has no video track.")?;
    let native = unsafe { src.reader.GetNativeMediaType(vi, 0) }.map_err(mf_err("The video track could not be read"))?;
    let (width, height) = display_size(&native)?;
    Ok(VideoInfo { duration: duration_of(&src.reader), width, height, has_audio: src.audio.is_some() })
}

/// Asks the reader for uncompressed video in `subtype` at exactly `w` x `h`.
fn set_video_output(src: &Source, subtype: &GUID, w: u32, h: u32) -> Result<(), String> {
    let vi = src.video.ok_or("This file has no video track.")?;
    unsafe {
        let t = MFCreateMediaType().map_err(mf_err("The video could not be decoded"))?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(mf_err("The video could not be decoded"))?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype).map_err(mf_err("The video could not be decoded"))?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(mf_err("The video could not be decoded"))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).map_err(mf_err("The video could not be decoded"))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(mf_err("The video could not be decoded"))?;
        src.reader.SetStreamSelection(vi, true).map_err(mf_err("The video could not be decoded"))?;
        src.reader.SetCurrentMediaType(vi, None, &t).map_err(mf_err("This video format cannot be decoded on this PC"))?;
    }
    Ok(())
}

fn seek(reader: &IMFSourceReader, seconds: f64) -> Result<(), String> {
    // A VT_I8 holding 100 ns units, as Media Foundation seeks take. Nothing in it needs freeing.
    let pos = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: secs_to_hns(seconds.max(0.0)) },
            }),
        },
    };
    unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pos) }.map_err(mf_err("The video could not seek"))
}

/// One decoded sample: which stream, its flags, time and data.
struct Read {
    stream: u32,
    flags: u32,
    time: i64,
    sample: Option<IMFSample>,
}

fn read(reader: &IMFSourceReader, stream: u32) -> Result<Read, String> {
    let (mut actual, mut flags, mut time) = (0u32, 0u32, 0i64);
    let mut sample: Option<IMFSample> = None;
    unsafe { reader.ReadSample(stream, 0, Some(&mut actual), Some(&mut flags), Some(&mut time), Some(&mut sample)) }
        .map_err(mf_err("The video could not be decoded"))?;
    if flags & READER_ERROR != 0 {
        return Err("The video could not be decoded: the file may be damaged.".into());
    }
    Ok(Read { stream: actual, flags, time, sample })
}

/// Copies an RGB32 sample of `w` x `h` into top-down BGRA with full opacity.
fn sample_bgra(sample: &IMFSample, w: u32, h: u32, default_stride: Option<i32>) -> Result<Vec<u8>, String> {
    let row = w as usize * 4;
    let mut out = vec![0u8; row * h as usize];
    unsafe {
        let buf = sample.ConvertToContiguousBuffer().map_err(mf_err("The frame could not be read"))?;
        if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
            let mut scan0: *mut u8 = std::ptr::null_mut();
            let mut pitch = 0i32;
            b2.Lock2D(&mut scan0, &mut pitch).map_err(mf_err("The frame could not be read"))?;
            if pitch.unsigned_abs() as usize >= row && !scan0.is_null() {
                for y in 0..h as usize {
                    let src = scan0.offset(y as isize * pitch as isize);
                    std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(y * row), row);
                }
            }
            let _ = b2.Unlock2D();
        } else {
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len)).map_err(mf_err("The frame could not be read"))?;
            if (len as usize) >= row * h as usize && !p.is_null() {
                let stride = default_stride.unwrap_or(row as i32);
                for y in 0..h as usize {
                    let line = if stride < 0 { h as usize - 1 - y } else { y };
                    std::ptr::copy_nonoverlapping(p.add(line * row), out.as_mut_ptr().add(y * row), row);
                }
            }
            let _ = buf.Unlock();
        }
    }
    for px in out.chunks_exact_mut(4) {
        px[3] = 255;
    }
    Ok(out)
}

fn default_stride(reader: &IMFSourceReader, stream: u32) -> Option<i32> {
    unsafe { reader.GetCurrentMediaType(stream).ok()?.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok().map(|v| v as i32) }
}

/// Reads RGB32 frames at `w` x `h` from the current position, calling `each(start, end, pixels)` with the time span
/// of every frame in seconds, until it returns false or the video ends. Pixels are decoded only when asked for by
/// `wanted(start, end)`.
fn for_each_frame(
    src: &Source,
    w: u32,
    h: u32,
    frame_len: f64,
    mut wanted: impl FnMut(f64, f64) -> bool,
    mut each: impl FnMut(f64, f64, Vec<u8>) -> Result<bool, String>,
) -> Result<(), String> {
    let vi = src.video.ok_or("This file has no video track.")?;
    let stride = default_stride(&src.reader, vi);
    loop {
        let r = read(&src.reader, vi)?;
        if r.flags & END_OF_STREAM != 0 {
            return Ok(());
        }
        let Some(sample) = r.sample else { continue };
        let t0 = r.time as f64 / HNS;
        let dur = unsafe { sample.GetSampleDuration() }.map(|d| d as f64 / HNS).unwrap_or(frame_len);
        let t1 = t0 + if dur > 0.0 { dur } else { frame_len };
        if !wanted(t0, t1) {
            continue;
        }
        let px = sample_bgra(&sample, w, h, stride)?;
        if !each(t0, t1, px)? {
            return Ok(());
        }
    }
}

/// The frame shown at `seconds`, as top-down BGRA at the display size. Past the end, the last frame.
pub fn frame_at(path: &Path, seconds: f64) -> Result<(Vec<u8>, u32, u32), String> {
    let _mf = MfSession::start()?;
    let src = open_reader(path, true)?;
    let vi = src.video.ok_or("This file has no video track.")?;
    let native = unsafe { src.reader.GetNativeMediaType(vi, 0) }.map_err(mf_err("The video track could not be read"))?;
    let (w, h) = display_size(&native)?;
    let (n, d) = frame_rate(&native);
    let frame_len = d as f64 / n as f64;
    set_video_output(&src, &MFVideoFormat_RGB32, w, h)?;
    let duration = duration_of(&src.reader);
    let mut target = seconds.max(0.0);
    // Past the end there is no frame ending later; step back to the last one.
    for _ in 0..3 {
        seek(&src.reader, target)?;
        let mut found: Option<Vec<u8>> = None;
        // The frame ending after the target is the one on screen at the target.
        for_each_frame(&src, w, h, frame_len, |_, t1| t1 > target + 1e-4, |_, _, px| {
            found = Some(px);
            Ok(false)
        })?;
        if let Some(px) = found {
            return Ok((px, w, h));
        }
        let back = if duration > 0.0 { duration - frame_len * 1.5 } else { target - 1.0 };
        target = back.min(target - frame_len).max(0.0);
    }
    Err("The video has no frame at that time.".into())
}

/// Checks a range against a video length and returns it clamped to the file.
fn check_range(start: f64, end: f64, duration: f64) -> Result<(f64, f64), String> {
    if !start.is_finite() || !end.is_finite() || start < 0.0 {
        return Err("The range is not valid.".into());
    }
    let end = if duration > 0.0 { end.min(duration) } else { end };
    if end - start < 0.01 {
        return Err("The range is empty. Set an end after the start.".into());
    }
    Ok((start, end))
}

/// Writes through `<output>.part`: runs `write` on the part path, then renames it to `output`. Removes the part on
/// any failure.
fn via_part(output: &Path, write: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let name = output.file_name().ok_or("The output file name is not valid.")?;
    let part = output.with_file_name(format!("{}.part", name.to_string_lossy()));
    let _ = std::fs::remove_file(&part);
    let result = write(&part).and_then(|_| {
        std::fs::rename(&part, output).map_err(|e| format!("The file could not be saved to {}: {e}.", output.display()))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// The H.264 bit rate for a size and frame rate: about 0.12 bits per pixel per frame, enough for screen content.
fn h264_bitrate(w: u32, h: u32, fps: f64) -> u32 {
    let bits = w as f64 * h as f64 * fps.clamp(1.0, 120.0) * 0.12;
    bits.clamp(1_000_000.0, 40_000_000.0) as u32
}

/// Clips an audio sample spanning `[t0, t0 + frames / rate)` to `[start, end)` and rebases it to `start`.
/// Returns the byte range to keep and the new time in seconds, or None when nothing is inside.
fn clip_audio(t0: f64, bytes: usize, block: usize, rate: u32, start: f64, end: f64) -> Option<(usize, usize, f64)> {
    if block == 0 || rate == 0 {
        return None;
    }
    let frames = bytes / block;
    let t1 = t0 + frames as f64 / rate as f64;
    if t1 <= start || t0 >= end {
        return None;
    }
    let skip = if t0 < start { ((start - t0) * rate as f64).round() as usize } else { 0 };
    let keep_end = if t1 > end { ((end - t0) * rate as f64).round() as usize } else { frames };
    let (a, b) = (skip.min(frames), keep_end.min(frames));
    if b <= a {
        return None;
    }
    let new_t = (t0 + a as f64 / rate as f64 - start).max(0.0);
    Some((a * block, b * block, new_t))
}

/// The output span of a video frame `[t0, t1)` inside `[start, end)`, rebased to `start`. None when outside.
fn clip_video(t0: f64, t1: f64, start: f64, end: f64) -> Option<(f64, f64)> {
    // Half a millisecond of slack absorbs rounding in 100 ns timestamps.
    if t1 <= start + 5e-4 || t0 >= end - 5e-4 {
        return None;
    }
    let a = t0.max(start);
    let b = t1.min(end);
    Some((a - start, b - a))
}

pub(crate) fn copy_sample(bytes: &[u8], time: f64, duration: f64) -> Result<IMFSample, String> {
    unsafe {
        let buf = MFCreateMemoryBuffer(bytes.len() as u32).map_err(mf_err("The clip could not be written"))?;
        let mut p: *mut u8 = std::ptr::null_mut();
        buf.Lock(&mut p, None, None).map_err(mf_err("The clip could not be written"))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = buf.Unlock();
        buf.SetCurrentLength(bytes.len() as u32).map_err(mf_err("The clip could not be written"))?;
        let s = MFCreateSample().map_err(mf_err("The clip could not be written"))?;
        s.AddBuffer(&buf).map_err(mf_err("The clip could not be written"))?;
        s.SetSampleTime(secs_to_hns(time)).map_err(mf_err("The clip could not be written"))?;
        s.SetSampleDuration(secs_to_hns(duration)).map_err(mf_err("The clip could not be written"))?;
        Ok(s)
    }
}

/// A sink writer for an MP4 at `path` (any extension), without throttling.
pub(crate) fn mp4_writer(path: &Path) -> Result<IMFSinkWriter, String> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 3).map_err(mf_err("The clip could not be created"))?;
        let attrs = attrs.ok_or("The clip could not be created.")?;
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4).map_err(mf_err("The clip could not be created"))?;
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1).map_err(mf_err("The clip could not be created"))?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1).map_err(mf_err("The clip could not be created"))?;
        MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)
            .map_err(|e| format!("The clip could not be created at {}: {}", path.display(), e.message().trim_end_matches(['.', ' ', '\r', '\n'])))
    }
}

/// Adds an H.264 stream of `w` x `h` at `rate` fed with frames of `input` subtype. Returns the stream index.
pub(crate) fn add_h264(writer: &IMFSinkWriter, input: &GUID, w: u32, h: u32, rate: (u32, u32), input_stride: Option<i32>) -> Result<u32, String> {
    let e = mf_err("The video encoder could not be set up");
    unsafe {
        let out = MFCreateMediaType().map_err(&e)?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(&e)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(&e)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, h264_bitrate(w, h, rate.0 as f64 / rate.1 as f64)).map_err(&e)?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(&e)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(&e)?;
        out.SetUINT64(&MF_MT_FRAME_RATE, pack(rate.0, rate.1)).map_err(&e)?;
        out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).map_err(&e)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32).map_err(&e)?;
        let index = writer.AddStream(&out).map_err(&e)?;
        let inp = MFCreateMediaType().map_err(&e)?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(&e)?;
        inp.SetGUID(&MF_MT_SUBTYPE, input).map_err(&e)?;
        inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(&e)?;
        inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).map_err(&e)?;
        inp.SetUINT64(&MF_MT_FRAME_RATE, pack(rate.0, rate.1)).map_err(&e)?;
        inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).map_err(&e)?;
        if let Some(s) = input_stride {
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, s as u32).map_err(&e)?;
        }
        writer.SetInputMediaType(index, &inp, None).map_err(&e)?;
        Ok(index)
    }
}

/// Adds an AAC stream fed with 16-bit PCM at `rate` Hz and `channels`. Returns the stream index.
pub(crate) fn add_aac(writer: &IMFSinkWriter, rate: u32, channels: u32) -> Result<u32, String> {
    let e = mf_err("The audio encoder could not be set up");
    unsafe {
        let out = MFCreateMediaType().map_err(&e)?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(&e)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(&e)?;
        out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(&e)?;
        out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate).map_err(&e)?;
        out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels).map_err(&e)?;
        // 192 kbit/s, one of the rates the Windows AAC encoder accepts.
        out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000).map_err(&e)?;
        let index = writer.AddStream(&out).map_err(&e)?;
        let inp = pcm_type(rate, channels).map_err(&e)?;
        writer.SetInputMediaType(index, &inp, None).map_err(&e)?;
        Ok(index)
    }
}

fn pcm_type(rate: u32, channels: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)?;
        t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 2)?;
        Ok(t)
    }
}

/// The PCM layout the reader will hand out for the audio track: the source's rate and channel count when the AAC
/// encoder takes them, else 48 kHz stereo (the reader resamples).
fn set_audio_output(src: &Source) -> Result<Option<(u32, u32)>, String> {
    let Some(ai) = src.audio else { return Ok(None) };
    unsafe {
        let native = src.reader.GetNativeMediaType(ai, 0).map_err(mf_err("The sound track could not be read"))?;
        let rate = native.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(48_000);
        let channels = native.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(2);
        let (rate, channels) = if matches!(rate, 44_100 | 48_000) && matches!(channels, 1 | 2) { (rate, channels) } else { (48_000, 2) };
        let t = pcm_type(rate, channels).map_err(mf_err("The sound track could not be decoded"))?;
        src.reader.SetStreamSelection(ai, true).map_err(mf_err("The sound track could not be decoded"))?;
        src.reader
            .SetCurrentMediaType(ai, None, &t)
            .map_err(|_| "The sound track could not be converted for the clip. Its format is not supported.".to_string())?;
        Ok(Some((rate, channels)))
    }
}

/// Writes `start`..`end` seconds of `input` to `output` as a new MP4 (H.264, plus AAC when the source has sound).
/// The cut is accurate to the frame: the video is decoded and encoded again, and the sound is cut to the sample.
pub fn trim(input: &Path, output: &Path, start: f64, end: f64) -> Result<(), String> {
    let _mf = MfSession::start()?;
    let src = open_reader(input, true)?;
    let vi = src.video.ok_or("This file has no video track.")?;
    let native = unsafe { src.reader.GetNativeMediaType(vi, 0) }.map_err(mf_err("The video track could not be read"))?;
    let (dw, dh) = display_size(&native)?;
    // H.264 needs even sizes.
    let (w, h) = ((dw & !1).max(2), (dh & !1).max(2));
    let rate = frame_rate(&native);
    let (start, end) = check_range(start, end, duration_of(&src.reader))?;
    set_video_output(&src, &MFVideoFormat_NV12, w, h)?;
    let audio = set_audio_output(&src)?;
    seek(&src.reader, start)?;
    via_part(output, |part| {
        let writer = mp4_writer(part)?;
        let wv = add_h264(&writer, &MFVideoFormat_NV12, w, h, rate, None)?;
        let wa = match audio {
            Some((r, c)) => Some((add_aac(&writer, r, c)?, r, c)),
            None => None,
        };
        unsafe { writer.BeginWriting() }.map_err(mf_err("The clip could not be started"))?;
        let frame_len = rate.1 as f64 / rate.0 as f64;
        let mut video_done = false;
        let mut audio_done = audio.is_none();
        let mut frames = 0u32;
        let e = mf_err("The clip could not be written");
        while !(video_done && audio_done) {
            let r = read(&src.reader, ANY_STREAM)?;
            let is_video = Some(r.stream) == src.video;
            if r.flags & END_OF_STREAM != 0 {
                if is_video {
                    video_done = true;
                } else {
                    audio_done = true;
                }
                continue;
            }
            let Some(sample) = r.sample else { continue };
            let t0 = r.time as f64 / HNS;
            if is_video {
                if video_done {
                    continue;
                }
                let dur = unsafe { sample.GetSampleDuration() }.map(|d| d as f64 / HNS).unwrap_or(0.0);
                let t1 = t0 + if dur > 0.0 { dur } else { frame_len };
                if t0 >= end - 5e-4 {
                    video_done = true;
                    let _ = unsafe { src.reader.SetStreamSelection(vi, false) };
                    continue;
                }
                if let Some((nt, nd)) = clip_video(t0, t1, start, end) {
                    unsafe {
                        sample.SetSampleTime(secs_to_hns(nt)).map_err(&e)?;
                        sample.SetSampleDuration(secs_to_hns(nd)).map_err(&e)?;
                        writer.WriteSample(wv, &sample).map_err(&e)?;
                    }
                    frames += 1;
                }
            } else if let Some((wa, arate, ch)) = wa {
                if audio_done {
                    continue;
                }
                if t0 >= end {
                    audio_done = true;
                    if let Some(ai) = src.audio {
                        let _ = unsafe { src.reader.SetStreamSelection(ai, false) };
                    }
                    continue;
                }
                unsafe {
                    let buf = sample.ConvertToContiguousBuffer().map_err(&e)?;
                    let mut p: *mut u8 = std::ptr::null_mut();
                    let mut len = 0u32;
                    buf.Lock(&mut p, None, Some(&mut len)).map_err(&e)?;
                    let bytes = std::slice::from_raw_parts(p, len as usize).to_vec();
                    let _ = buf.Unlock();
                    let block = ch as usize * 2;
                    if let Some((a, b, nt)) = clip_audio(t0, bytes.len(), block, arate, start, end) {
                        let nd = ((b - a) / block) as f64 / arate as f64;
                        let s = copy_sample(&bytes[a..b], nt, nd)?;
                        writer.WriteSample(wa, &s).map_err(&e)?;
                    }
                }
            }
        }
        if frames == 0 {
            return Err("The range has no video frames.".into());
        }
        unsafe { writer.Finalize() }.map_err(mf_err("The clip could not be finished"))
    })
}

/// The GIF size for a video of `w` x `h`: at most `max_width` wide, same shape.
fn gif_size(w: u32, h: u32, max_width: u32) -> (u32, u32) {
    let gw = w.min(max_width.max(16));
    let gh = ((h as f64 * gw as f64 / w.max(1) as f64).round() as u32).max(1);
    (gw & !1, gh & !1)
}

/// The display time of each GIF frame in milliseconds, in whole centiseconds (all GIF can store), spread so the
/// total stays on time: 12 fps alternates 80 and 90 ms.
fn gif_delay_ms(index: u64, fps: u32) -> u32 {
    let at = |k: u64| (k as f64 * 100.0 / fps as f64).round() as u64;
    ((at(index + 1) - at(index)).max(1) * 10) as u32
}

/// Writes `start`..`end` seconds of `input` as a looping GIF at `fps` frames per second, at most `max_width` wide.
/// Each frame gets its own palette. Ranges over 30 seconds are refused: the file would be very large.
pub fn to_gif(input: &Path, output: &Path, start: f64, end: f64, fps: u32, max_width: u32) -> Result<(), String> {
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame, RgbaImage};

    if end - start > GIF_MAX_SECONDS + 1e-6 {
        return Err("A GIF can be at most 30 seconds long. Set a shorter range.".into());
    }
    let fps = if fps == 0 { 12 } else { fps.min(50) };
    let max_width = if max_width == 0 { 720 } else { max_width };
    let _mf = MfSession::start()?;
    let src = open_reader(input, true)?;
    let vi = src.video.ok_or("This file has no video track.")?;
    let native = unsafe { src.reader.GetNativeMediaType(vi, 0) }.map_err(mf_err("The video track could not be read"))?;
    let (dw, dh) = display_size(&native)?;
    let (gw, gh) = gif_size(dw, dh, max_width);
    let rate = frame_rate(&native);
    let frame_len = rate.1 as f64 / rate.0 as f64;
    let (start, end) = check_range(start, end, duration_of(&src.reader))?;
    set_video_output(&src, &MFVideoFormat_RGB32, gw, gh)?;
    seek(&src.reader, start)?;
    let total = ((end - start) * fps as f64).ceil().max(1.0) as u64;
    via_part(output, |part| {
        let file = std::fs::File::create(part).map_err(|e| format!("The GIF could not be created at {}: {e}.", output.display()))?;
        let mut enc = GifEncoder::new_with_speed(std::io::BufWriter::new(file), 10);
        enc.set_repeat(Repeat::Infinite).map_err(|e| format!("The GIF could not be written: {e}"))?;
        let next = std::cell::Cell::new(0u64);
        let mut last: Option<Vec<u8>> = None;
        let push = |enc: &mut GifEncoder<std::io::BufWriter<std::fs::File>>, px: &[u8], k: u64| -> Result<(), String> {
            let mut rgba = px.to_vec();
            for p in rgba.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
            let img = RgbaImage::from_raw(gw, gh, rgba).ok_or("The GIF frame has an unexpected size.")?;
            let frame = Frame::from_parts(img, 0, 0, Delay::from_numer_denom_ms(gif_delay_ms(k, fps), 1));
            enc.encode_frame(frame).map_err(|e| format!("The GIF could not be written: {e}"))
        };
        let tick = |k: u64| start + k as f64 / fps as f64;
        for_each_frame(
            &src,
            gw,
            gh,
            frame_len,
            |_, t1| next.get() < total && t1 > tick(next.get()),
            |_, t1, px| {
                while next.get() < total && tick(next.get()) < t1 {
                    push(&mut enc, &px, next.get())?;
                    next.set(next.get() + 1);
                }
                last = Some(px);
                Ok(next.get() < total)
            },
        )?;
        // The video ended before the range did: hold the last frame.
        if let Some(px) = last.as_ref() {
            while next.get() < total {
                push(&mut enc, px, next.get())?;
                next.set(next.get() + 1);
            }
        }
        if next.get() == 0 {
            return Err("The range has no video frames.".into());
        }
        drop(enc);
        Ok(())
    })
}

/// `<stem> (suffix).ext` next to `input`, or `<stem> (suffix 2).ext` and so on when that name is taken.
pub fn derived_name(input: &Path, suffix: &str, ext: &str) -> PathBuf {
    let dir = input.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = input.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "Video".into());
    let ext = ext.trim_start_matches('.');
    let first = dir.join(format!("{stem} ({suffix}).{ext}"));
    if !first.exists() {
        return first;
    }
    (2..10_000)
        .map(|n| dir.join(format!("{stem} ({suffix} {n}).{ext}")))
        .find(|p| !p.exists())
        .unwrap_or_else(|| dir.join(format!("{stem} ({suffix} {}).{ext}", std::process::id())))
}

/// Writes a synthetic test video: `seconds` long at 30 fps, `w` x `h`, a dark background with a coral block moving
/// right 100 px per second from x = 40, the frame number in binary as white cells along the top, and a 440 Hz tone
/// at 48 kHz stereo when `audio` is set.
#[cfg(test)]
pub(crate) fn write_test_video(path: &Path, seconds: u32, w: u32, h: u32, audio: bool) -> Result<(), String> {
    let _mf = MfSession::start()?;
    let writer = mp4_writer(path)?;
    let vs = add_h264(&writer, &MFVideoFormat_RGB32, w, h, (30, 1), Some(w as i32 * 4))?;
    let aus = if audio { Some(add_aac(&writer, 48_000, 2)?) } else { None };
    let e = mf_err("The test video could not be written");
    unsafe { writer.BeginWriting() }.map_err(&e)?;
    let frames = seconds * 30;
    let frame_hns = |k: u32| k as i64 * 10_000_000 / 30;
    let mut px = vec![0u8; (w * h * 4) as usize];
    for k in 0..frames {
        test_frame(&mut px, w, h, k);
        let s = copy_sample(&px, 0.0, 0.0)?;
        unsafe {
            s.SetSampleTime(frame_hns(k)).map_err(&e)?;
            s.SetSampleDuration(frame_hns(k + 1) - frame_hns(k)).map_err(&e)?;
            writer.WriteSample(vs, &s).map_err(&e)?;
        }
        if let Some(a) = aus {
            // One video frame of sound: 1600 stereo samples.
            let n0 = k as u64 * 1600;
            let mut pcm = Vec::with_capacity(1600 * 4);
            for i in 0..1600u64 {
                let t = (n0 + i) as f64 / 48_000.0;
                let v = ((t * 440.0 * std::f64::consts::TAU).sin() * 8000.0) as i16;
                pcm.extend_from_slice(&v.to_le_bytes());
                pcm.extend_from_slice(&v.to_le_bytes());
            }
            let s = copy_sample(&pcm, n0 as f64 / 48_000.0, 1600.0 / 48_000.0)?;
            unsafe { writer.WriteSample(a, &s) }.map_err(&e)?;
        }
    }
    unsafe { writer.Finalize() }.map_err(&e)
}

/// Where the coral block of the test video starts on frame `k` (left, top), 80 x 80 px.
#[cfg(test)]
pub(crate) fn test_block_x(k: u32) -> u32 {
    40 + k * 100 / 30
}

#[cfg(test)]
fn test_frame(px: &mut [u8], w: u32, h: u32, k: u32) {
    for p in px.chunks_exact_mut(4) {
        p.copy_from_slice(&[0x24, 0x26, 0x26, 255]);
    }
    let mut fill = |x0: u32, y0: u32, x1: u32, y1: u32, c: [u8; 4]| {
        for y in y0..y1.min(h) {
            for x in x0..x1.min(w) {
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&c);
            }
        }
    };
    let bx = test_block_x(k);
    fill(bx, 140, bx + 80, 220, [0x57, 0x77, 0xD9, 255]);
    for bit in 0..8 {
        if k >> bit & 1 == 1 {
            fill(bit * 40 + 8, 8, bit * 40 + 40, 40, [255, 255, 255, 255]);
        }
    }
}

/// Reads the frame number the test video draws along the top.
#[cfg(test)]
pub(crate) fn test_frame_number(px: &[u8], w: u32) -> u32 {
    (0..8).filter(|bit| {
        let (x, y) = (bit * 40 + 24, 24);
        let i = ((y * w + x) * 4) as usize;
        px[i + 1] > 128
    })
    .fold(0, |acc, bit| acc | 1 << bit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media_dir(name: &str) -> PathBuf {
        let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("test-media-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn audio_is_cut_to_the_sample_and_rebased() {
        // 1 s of 48 kHz stereo starting at 0.5 s, cut to 1.0..1.2.
        let (a, b, t) = clip_audio(0.5, 48_000 * 4, 4, 48_000, 1.0, 1.2).unwrap();
        assert_eq!(a, 24_000 * 4);
        assert_eq!(b, 33_600 * 4);
        assert!(t.abs() < 1e-9);
        assert!(clip_audio(0.0, 4800 * 4, 4, 48_000, 1.0, 2.0).is_none());
    }

    #[test]
    fn video_frames_covering_the_start_are_kept() {
        assert_eq!(clip_video(0.9, 1.1, 1.0, 3.0).map(|(t, _)| t), Some(0.0));
        assert!(clip_video(0.5, 0.9, 1.0, 3.0).is_none());
        assert!(clip_video(3.0, 3.03, 1.0, 3.0).is_none());
    }

    #[test]
    fn gif_delays_add_up_to_real_time() {
        let total: u32 = (0..12).map(|k| gif_delay_ms(k, 12)).sum();
        assert_eq!(total, 1000);
        assert_eq!(gif_size(1920, 1080, 720), (720, 404));
        assert_eq!(gif_size(640, 360, 720), (640, 360));
    }

    #[test]
    fn derived_names_never_overwrite() {
        let d = media_dir("names");
        let input = d.join("Rec.mp4");
        assert_eq!(derived_name(&input, "clip", "mp4"), d.join("Rec (clip).mp4"));
        std::fs::write(d.join("Rec (clip).mp4"), b"x").unwrap();
        assert_eq!(derived_name(&input, "clip", ".mp4"), d.join("Rec (clip 2).mp4"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn real_video_round_trip() {
        let d = media_dir("video");
        let src = d.join("test.mp4");
        write_test_video(&src, 4, 640, 360, true).unwrap();

        let i = info(&src).unwrap();
        assert!((i.duration - 4.0).abs() < 0.1, "duration {}", i.duration);
        assert_eq!((i.width, i.height), (640, 360));
        assert!(i.has_audio);

        // Frame at 1.5 s is frame 45: the block's left edge is at 40 + 150 = 190.
        let (px, w, h) = frame_at(&src, 1.5).unwrap();
        assert_eq!((w, h), (640, 360));
        let n = test_frame_number(&px, w);
        assert!((44..=46).contains(&n), "frame number {n}");
        let at = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            [px[i], px[i + 1], px[i + 2]]
        };
        let bx = test_block_x(n);
        let inside = at(bx + 40, 180);
        assert!(inside[2] > 180 && inside[0] < 130, "block colour {inside:?}");
        let before = at(bx.saturating_sub(10), 180);
        assert!(before[2] < 80, "background left of the block {before:?}");
        // The last line is real picture, not coding padding.
        let bottom = at(320, 359);
        assert!(bottom[0] < 80 && bottom[2] < 80, "bottom row {bottom:?}");

        // Trim 1..3 s: about 2 s, still with sound, first frame is frame 30.
        let clip = d.join("clip.mp4");
        trim(&src, &clip, 1.0, 3.0).unwrap();
        assert!(!d.join("clip.mp4.part").exists());
        let ci = info(&clip).unwrap();
        assert!((ci.duration - 2.0).abs() < 0.1, "clip duration {}", ci.duration);
        assert!(ci.has_audio);
        let (cpx, cw, _) = frame_at(&clip, 0.0).unwrap();
        let first = test_frame_number(&cpx, cw);
        assert!((29..=31).contains(&first), "first clip frame {first}");

        // GIF of 1..3 s at 12 fps: 24 frames, 640 wide.
        let gif = d.join("clip.gif");
        to_gif(&src, &gif, 1.0, 3.0, 12, 720).unwrap();
        let frames = {
            use image::AnimationDecoder;
            let dec = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(std::fs::File::open(&gif).unwrap())).unwrap();
            dec.into_frames().collect_frames().unwrap()
        };
        assert!((23..=25).contains(&frames.len()), "gif frames {}", frames.len());
        assert_eq!(frames[0].buffer().dimensions(), (640, 360));
        let small = d.join("small.gif");
        to_gif(&src, &small, 0.0, 1.0, 12, 320).unwrap();
        assert_eq!(image::image_dimensions(&small).unwrap(), (320, 180));

        // Over 30 s is refused before any work, and leaves no file.
        let long = d.join("long.gif");
        let err = to_gif(&src, &long, 0.0, 31.0, 12, 720).unwrap_err();
        assert!(err.contains("30 seconds"), "{err}");
        assert!(!long.exists() && !d.join("long.gif.part").exists());

        // A bad range fails and leaves no part file.
        assert!(trim(&src, &d.join("bad.mp4"), 3.0, 1.0).is_err());
        assert!(!d.join("bad.mp4.part").exists());

        let _ = std::fs::remove_dir_all(d);
    }
}
