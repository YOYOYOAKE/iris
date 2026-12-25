use std::time::{Duration, Instant};

use windows::core::{Error, Interface, Result};
use windows::Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Capture::Frames::{
    MediaFrameReaderStartStatus, MediaFrameSourceGroup, MediaFrameSourceKind,
};
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, MediaCaptureMemoryPreference,
    MediaCaptureSharingMode, StreamingCaptureMode,
};
use windows::Win32::System::WinRT::IMemoryBufferByteAccess;

pub struct GrayFrame {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl GrayFrame {
    pub fn mean_luma(&self) -> f32 {
        if self.data.is_empty() {
            return 0.0;
        }
        let sum: u64 = self.data.iter().map(|&b| b as u64).sum();
        sum as f32 / self.data.len() as f32
    }
}

fn find_ir_group() -> Result<(MediaFrameSourceGroup, String)> {
    let groups = MediaFrameSourceGroup::FindAllAsync()?.join()?;
    let mut fallback: Option<(MediaFrameSourceGroup, String)> = None;
    for g in &groups {
        let name = g.DisplayName()?.to_string_lossy();
        let infos = g.SourceInfos()?;
        let mut has_ir = false;
        for si in &infos {
            let k = si.SourceKind().ok();
            if k == Some(MediaFrameSourceKind::Infrared) {
                has_ir = true;
            }
            if std::env::var("IR_DEBUG").is_ok() {
                eprintln!("  [group] {name} -> source kind={k:?}");
            }
        }
        if has_ir {
            if name.to_ascii_uppercase().contains("IR") {
                return Ok((g, name));
            }
            if fallback.is_none() {
                fallback = Some((g, name));
            }
        }
    }
    if std::env::var("IR_DEBUG").is_ok() {
        eprintln!("  [groups total] {}", groups.Size().unwrap_or(0));
    }
    fallback.ok_or_else(|| Error::from_hresult(windows::core::HRESULT(0x80070490_u32 as i32)))
}

fn software_bitmap_to_gray8(sb: &SoftwareBitmap) -> Result<GrayFrame> {
    let owned_converted;
    let src = if sb.BitmapPixelFormat()? != BitmapPixelFormat::Gray8 {
        owned_converted = SoftwareBitmap::Convert(sb, BitmapPixelFormat::Gray8)?;
        &owned_converted
    } else {
        sb
    };

    let width = src.PixelWidth()? as usize;
    let height = src.PixelHeight()? as usize;
    let buffer = src.LockBuffer(BitmapBufferAccessMode::Read)?;
    let plane = buffer.GetPlaneDescription(0)?;
    let stride = plane.Stride as usize;
    let start = plane.StartIndex as usize;

    let reference = buffer.CreateReference()?;
    let byte_access: IMemoryBufferByteAccess = reference.cast()?;

    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut capacity: u32 = 0;
    unsafe {
        byte_access.GetBuffer(&mut ptr, &mut capacity)?;
        let cap = capacity as usize;
        let needed = start + height * stride;
        if ptr.is_null() || cap < needed {
            return Err(Error::from_hresult(windows::core::HRESULT(0x80070057_u32 as i32)));
        }
        let slice = std::slice::from_raw_parts(ptr, cap);
        let mut out = Vec::with_capacity(width * height);
        for y in 0..height {
            let row_start = start + y * stride;
            out.extend_from_slice(&slice[row_start..row_start + width]);
        }
        Ok(GrayFrame {
            width,
            height,
            data: out,
        })
    }
}

/// Briefly open the Infrared camera, discard warm-up frames, capture `count` Gray8 frames, and close immediately.
pub fn capture_ir_frames(
    count: usize,
    warmup_frames: usize,
    timeout: Duration,
    prefer_exclusive: bool,
) -> Result<(Vec<GrayFrame>, String)> {
    let (group, name) = find_ir_group()?;
    let modes = if prefer_exclusive {
        [
            (MediaCaptureSharingMode::ExclusiveControl, "ExclusiveControl"),
            (MediaCaptureSharingMode::SharedReadOnly, "SharedReadOnly"),
        ]
    } else {
        [
            (MediaCaptureSharingMode::SharedReadOnly, "SharedReadOnly"),
            (MediaCaptureSharingMode::ExclusiveControl, "ExclusiveControl"),
        ]
    };

    let mut last_err = Error::from_hresult(windows::core::HRESULT(0x80004005_u32 as i32));
    for (mode, mode_label) in modes {
        match try_capture_with_mode(&group, mode, count, warmup_frames, timeout) {
            Ok(frames) => return Ok((frames, format!("{name} ({mode_label})"))),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn try_capture_with_mode(
    group: &MediaFrameSourceGroup,
    mode: MediaCaptureSharingMode,
    count: usize,
    warmup_frames: usize,
    timeout: Duration,
) -> Result<Vec<GrayFrame>> {
    let mc = MediaCapture::new()?;
    let settings = MediaCaptureInitializationSettings::new()?;
    settings.SetSourceGroup(group)?;
    settings.SetStreamingCaptureMode(StreamingCaptureMode::Video)?;
    settings.SetMemoryPreference(MediaCaptureMemoryPreference::Cpu)?;
    settings.SetSharingMode(mode)?;
    mc.InitializeWithSettingsAsync(&settings)?.join()?;

    let mut ir_source = None;
    for pair in mc.FrameSources()? {
        let src = pair.Value()?;
        if src.Info()?.SourceKind()? == MediaFrameSourceKind::Infrared {
            ir_source = Some(src);
            break;
        }
    }
    let ir_source = ir_source
        .ok_or_else(|| Error::from_hresult(windows::core::HRESULT(0x80070490_u32 as i32)))?;

    let reader = mc.CreateFrameReaderAsync(&ir_source)?.join()?;
    let status = reader.StartAsync()?.join()?;
    if status != MediaFrameReaderStartStatus::Success {
        let _ = reader.Close();
        let _ = mc.Close();
        return Err(Error::from_hresult(windows::core::HRESULT(0x80004005_u32 as i32)));
    }

    let mut frames = Vec::with_capacity(count);
    let mut seen = 0usize;
    let mut skipped_dark = 0usize;
    let mut last_ts: Option<i64> = None;
    let deadline = Instant::now() + timeout;
    while frames.len() < count && Instant::now() < deadline {
        if let Ok(frame) = reader.TryAcquireLatestFrame() {
            let ts = frame
                .SystemRelativeTime()
                .and_then(|r| r.Value())
                .map(|t| t.duration)
                .ok();
            let is_dup = ts.is_some() && ts == last_ts;
            if !is_dup {
                last_ts = ts;
                if let Ok(vmf) = frame.VideoMediaFrame() {
                    if let Ok(sb) = vmf.SoftwareBitmap() {
                        if let Ok(gray) = software_bitmap_to_gray8(&sb) {
                            if gray.mean_luma() < 5.0 && skipped_dark < 6 {
                                skipped_dark += 1;
                            } else {
                                seen += 1;
                                if seen > warmup_frames {
                                    frames.push(gray);
                                }
                            }
                        }
                    }
                }
            }
            let _ = frame.Close();
            std::thread::sleep(Duration::from_millis(20));
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    let _ = reader.StopAsync().and_then(|op| op.join());
    let _ = reader.Close();
    let _ = mc.Close();

    if frames.is_empty() {
        return Err(Error::from_hresult(windows::core::HRESULT(0x800705B4_u32 as i32)));
    }
    Ok(frames)
}
