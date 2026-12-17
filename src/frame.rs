//! Extract the frame that was on screen at a session time into a PNG (Media Foundation + WIC).
//!
//! The decoder's native NV12 output is converted to RGB here (Media Foundation's built-in
//! NV12->RGB32 path in the Source Reader produced washed-out, striped images), using the
//! stream's own colour matrix and range, and cropped to the real frame size (H.264 pads to 16).

use crate::analyze::{frame_at, load_frames, segment_file};
use crate::util::{read_json, wide};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VT_I8;

pub fn extract(dir: &Path, t: f64, out: Option<PathBuf>) -> Result<Value> {
    let session = read_json(&dir.join("session.json"))?;
    let frames = load_frames(dir)?;
    let i = frame_at(&frames, t).ok_or_else(|| anyhow!("session has no video frames"))?;
    let fr = &frames[i];
    if t < fr.t {
        bail!("video starts at t={:.3}s (encoder start-up); t={t} is before the first frame", fr.t);
    }
    let seg = &session["video"]["segments"][fr.segment as usize];
    let crop = (seg["width"].as_u64().unwrap_or(0) as u32, seg["height"].as_u64().unwrap_or(0) as u32);
    let video = dir.join(segment_file(&session, fr.segment));
    let out = out.unwrap_or_else(|| dir.join(format!("frame_{t:.3}.png")));
    let fps = session["settings"]["fps"].as_f64().unwrap_or(30.0);
    let (w, h) = decode_to_png(&video, fr.video_time, fps, crop, &out)?;
    Ok(json!({
        "path": out,
        "requested_t": t,
        "frame_t": fr.t,
        "content_t": fr.content_t,
        "segment": fr.segment,
        "frame": fr.frame,
        "video": video,
        "video_time": fr.video_time,
        "width": w,
        "height": h,
    }))
}

fn decode_to_png(video: &Path, video_time: f64, fps: f64, crop: (u32, u32), out: &Path) -> Result<(u32, u32)> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let r = decode_inner(video, video_time, fps, crop, out);
        let _ = MFShutdown();
        r
    }
}

unsafe fn decode_inner(video: &Path, video_time: f64, fps: f64, crop: (u32, u32), out: &Path) -> Result<(u32, u32)> {
    unsafe {
        let url = wide(&video.to_string_lossy());
        let reader = MFCreateSourceReaderFromURL(PCWSTR(url.as_ptr()), None).with_context(|| format!("opening {}", video.display()))?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(stream, None, &mt).context("decoder cannot output NV12")?;

        let target = (video_time * 1e7) as i64;
        let mut pv = PROPVARIANT::default();
        (*pv.Anonymous.Anonymous).vt = VT_I8;
        (*pv.Anonymous.Anonymous).Anonymous.hVal = target.max(0);
        reader.SetCurrentPosition(&GUID::zeroed(), &pv)?;

        // Seeking lands on the keyframe before the target; decode forward to the target frame.
        let half = (1e7 / fps / 2.0) as i64;
        let mut chosen = None;
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample = None;
            reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            if let Some(s) = sample {
                let done = ts >= target - half;
                chosen = Some(s);
                if done {
                    break;
                }
            }
        }
        let sample = chosen.ok_or_else(|| anyhow!("no frame decoded at {video_time:.3}s"))?;
        let cur = reader.GetCurrentMediaType(stream)?;
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (fw, fh) = ((size >> 32) as u32, (size & 0xFFFF_FFFF) as u32);
        let bt709 = match cur.GetUINT32(&MF_MT_YUV_MATRIX) {
            Ok(m) => m != MFVideoTransferMatrix_BT601.0 as u32,
            Err(_) => fh >= 720,
        };
        let full_range = cur.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).map(|r| r == MFNominalRange_0_255.0 as u32).unwrap_or(false);
        let (w, h) = if crop.0 > 0 && crop.0 <= fw && crop.1 > 0 && crop.1 <= fh { crop } else { (fw, fh) };

        let buffer = sample.ConvertToContiguousBuffer()?;
        let bgr = if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
            let mut scan0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            b2.Lock2D(&mut scan0, &mut pitch)?;
            let pitch = pitch.unsigned_abs() as usize;
            let data = std::slice::from_raw_parts(scan0, pitch * fh as usize * 3 / 2);
            let r = nv12_to_bgr(data, pitch, fh as usize, w as usize, h as usize, bt709, full_range);
            b2.Unlock2D()?;
            r
        } else {
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut p, None, Some(&mut len))?;
            let pitch = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| (s as i32).unsigned_abs() as usize).unwrap_or(fw as usize);
            let need = pitch * fh as usize * 3 / 2;
            if (len as usize) < need {
                buffer.Unlock()?;
                bail!("decoded buffer too small ({len} < {need})");
            }
            let r = nv12_to_bgr(std::slice::from_raw_parts(p, need), pitch, fh as usize, w as usize, h as usize, bt709, full_range);
            buffer.Unlock()?;
            r
        };
        write_png(out, w, h, &bgr)?;
        Ok((w, h))
    }
}

/// NV12 (Y plane, then interleaved UV at half resolution) -> 24-bit BGR, cropped to `w` x `h`.
pub fn nv12_to_bgr(data: &[u8], pitch: usize, coded_h: usize, w: usize, h: usize, bt709: bool, full: bool) -> Vec<u8> {
    let (kr, kb) = if bt709 { (0.2126, 0.0722) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let (ys, yo, cs) = if full { (1.0, 0.0, 1.0) } else { (255.0 / 219.0, 16.0, 255.0 / 224.0) };
    let uv = &data[pitch * coded_h..];
    let mut out = vec![0u8; w * h * 3];
    let clamp = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    for y in 0..h {
        for x in 0..w {
            let yy = (data[y * pitch + x] as f64 - yo) * ys;
            let ci = (y / 2) * pitch + (x & !1);
            let cb = (uv[ci] as f64 - 128.0) * cs;
            let cr = (uv[ci + 1] as f64 - 128.0) * cs;
            let r = yy + 2.0 * (1.0 - kr) * cr;
            let b = yy + 2.0 * (1.0 - kb) * cb;
            let g = (yy - kr * r - kb * b) / kg;
            let o = (y * w + x) * 3;
            out[o] = clamp(b);
            out[o + 1] = clamp(g);
            out[o + 2] = clamp(r);
        }
    }
    out
}

pub(crate) fn write_png(path: &Path, w: u32, h: u32, bgr: &[u8]) -> Result<()> {
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        let p = wide(&path.to_string_lossy());
        stream.InitializeFromFilename(PCWSTR(p.as_ptr()), GENERIC_WRITE.0)?;
        let enc = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.ok_or_else(|| anyhow!("WIC frame"))?;
        frame.Initialize(None)?;
        frame.SetSize(w, h)?;
        // WIC may substitute a format it prefers; insist on the one our buffer uses.
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        if fmt != GUID_WICPixelFormat24bppBGR {
            bail!("PNG encoder refused 24bpp BGR (offered {fmt:?})");
        }
        frame.WritePixels(h, w * 3, bgr)?;
        frame.Commit()?;
        enc.Commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::nv12_to_bgr;
    #[test]
    fn colors() {
        // 2x2 frame, limited-range BT.709: pure red is Y=63, Cb=102, Cr=240.
        let data = [63u8, 63, 63, 63, 102, 240];
        let px = nv12_to_bgr(&data, 2, 2, 2, 2, true, false);
        assert!(px[2] > 250 && px[1] < 5 && px[0] < 5, "{:?}", &px[..3]);
        // Mid grey: Y=126, neutral chroma.
        let px = nv12_to_bgr(&[126, 126, 126, 126, 128, 128], 2, 2, 2, 2, true, false);
        assert!((px[0] as i32 - px[2] as i32).abs() <= 1 && px[1] > 120 && px[1] < 135);
    }
}
