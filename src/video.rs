//! Screen capture + hardware encoding, entirely on the GPU.
//!
//! Windows.Graphics.Capture (cursor included, survives fullscreen/mode switches) delivers frames as
//! D3D11 textures on our device. On every tick of the requested frame rate the newest frame is
//! copied (GPU->GPU) into a texture from Media Foundation's sample pool and handed to the hardware
//! H.264/HEVC encoder MFT (NVENC / AMF / Quick Sync) through the Sink Writer, which also does the
//! BGRA->NV12 conversion on the GPU. Pixels never touch system memory.
//!
//! Output is fragmented MP4, so a crash or power loss leaves a playable file.
//! `frames.csv` maps every video frame to the session clock (same QPC clock as inputs/stats):
//!   t          = when the frame was grabbed for encoding
//!   content_t  = when Windows composed the pixels shown in that frame
//!   video_time = presentation time inside the segment's mp4

use crate::clock::now_ns;
use crate::displays::Monitor;
use crate::overlay::{OverlayReceiver, OverlayRenderer, OverlayState};
use crate::util::wide;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::{IInspectable, Interface, GUID, PCWSTR};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, GetCurrentThread, SetThreadPriority, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, THREAD_PRIORITY_ABOVE_NORMAL, TIMER_ALL_ACCESS,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VideoConfig {
    pub fps: u32,
    pub quality: u32,
    pub bitrate_mbps: Option<f64>,
    pub codec: Codec,
    pub cursor: bool,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct SegmentInfo {
    pub file: String,
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub new_frames: u64,
    pub dropped_ticks: u64,
    pub encoder: String,
    pub hardware: bool,
    pub rate_control: String,
    pub bitrate_kbps: u32,
    pub first_t: f64,
    pub last_t: f64,
}

#[derive(Default)]
pub struct VideoShared {
    pub frames: AtomicU64,
    pub new_frames: AtomicU64,
    pub dropped: AtomicU64,
    pub started: AtomicBool,
    pub finished: AtomicBool,
    pub segments: Mutex<Vec<SegmentInfo>>,
    pub current: Mutex<Option<SegmentInfo>>,
    pub error: Mutex<Option<String>>,
}

pub fn spawn(
    cfg: VideoConfig,
    mon: Monitor,
    dir: PathBuf,
    t0: i64,
    stop: Arc<AtomicBool>,
    shared: Arc<VideoShared>,
    overlay: Option<OverlayReceiver>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("video".into())
        .spawn(move || {
            if let Err(e) = run(&cfg, &mon, &dir, t0, &stop, &shared, overlay) {
                *shared.error.lock().unwrap() = Some(format!("{e:#}"));
            }
            shared.finished.store(true, Ordering::SeqCst);
        })
        .expect("spawn video thread")
}

struct Latest {
    frame: Direct3D11CaptureFrame,
    content_ns: i64,
    size: SizeInt32,
    seq: u64,
}

/// Sub-millisecond sleeps via a high-resolution waitable timer (default Windows timers tick at
/// ~15.6 ms, which would make frame sampling jitter by a whole frame at 60 fps).
struct Sleeper(Option<HANDLE>);

impl Sleeper {
    fn new() -> Self {
        let h = unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) };
        Self(h.ok())
    }

    fn sleep_ns(&self, ns: i64) {
        match self.0 {
            Some(h) => unsafe {
                let due = -(ns / 100).max(1); // relative, 100 ns units
                if SetWaitableTimer(h, &due, 0, None, None, false).is_ok() {
                    WaitForSingleObject(h, INFINITE);
                } else {
                    std::thread::sleep(Duration::from_nanos(ns as u64));
                }
            },
            None => std::thread::sleep(Duration::from_nanos(ns as u64)),
        }
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

struct MfGuard;
impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

fn create_device(adapter_index: u32) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let adapter: IDXGIAdapter = factory.EnumAdapters1(adapter_index)?.cast()?;
        let mut device = None;
        let mut ctx = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )
        .context("D3D11CreateDevice")?;
        Ok((device.unwrap(), ctx.unwrap()))
    }
}

fn texture_of(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    Ok(unsafe { access.GetInterface::<ID3D11Texture2D>()? })
}

fn segment_name(seg: u32) -> String {
    if seg == 0 { "video.mp4".into() } else { format!("video_{seg:03}.mp4") }
}

fn run(
    cfg: &VideoConfig,
    mon: &Monitor,
    dir: &Path,
    t0: i64,
    stop: &AtomicBool,
    shared: &VideoShared,
    overlay_rx: Option<OverlayReceiver>,
) -> Result<()> {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
    }
    let _mf = MfGuard;

    let (device, ctx) = create_device(mon.adapter_index)?;
    unsafe {
        // The encoder and our copy share the immediate context from different threads.
        let mt: ID3D11Multithread = device.cast()?;
        let _ = mt.SetMultithreadProtected(true);
    }
    let dxgi_device: IDXGIDevice = device.cast()?;
    let winrt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? }.cast()?;

    let mut reset_token = 0u32;
    let mut manager = None;
    unsafe {
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)?;
    }
    let manager = manager.ok_or_else(|| anyhow!("no DXGI device manager"))?;
    unsafe { manager.ResetDevice(&device, reset_token)? };

    // Encoder start-up is the slowest part of starting (driver encoder load ~1 s, each sink
    // writer ~0.5 s), so it runs on helper threads while capture spins up:
    // * warm-up: a throwaway encoder that loads the driver's encoder (otherwise the first real
    //   write stalls and the first second of video freezes on one frame);
    // * the real first segment, opened at the monitor's size (used if the first frame matches).
    let guess = (mon.width.max(0) as u32 & !1, mon.height.max(0) as u32 & !1);
    let warmup = spawn_mta((device.clone(), ctx.clone(), manager.clone(), dir.to_path_buf(), guess, cfg.clone()), |(device, ctx, manager, dir, (w, h), cfg)| {
        let started = now_ns();
        let warm = dir.join(".encoder-warmup.mp4");
        if w > 0 && h > 0 {
            if let (Ok(tex), Ok(e)) = (blank_texture(&device, w, h), Encoder::new(&manager, &warm, w, h, &cfg)) {
                let period = 1_000_000_000i64 / cfg.fps as i64;
                for i in 0..3 {
                    let _ = e.write(&ctx, &tex, i * period, period, &mut |_| Ok(()));
                }
                let _ = e.finish();
            }
        }
        let _ = std::fs::remove_file(&warm);
        eprintln!("[video] encoder warm-up took {} ms", (now_ns() - started) / 1_000_000);
    });
    let preopen = spawn_mta((manager.clone(), dir.join(segment_name(0)), guess, cfg.clone()), |(manager, path, (w, h), cfg)| {
        let started = now_ns();
        let e = Encoder::new(&manager, &path, w, h, &cfg);
        (e, (now_ns() - started) / 1_000_000)
    });

    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(mon.hmonitor()) }.context("capture item for monitor")?;
    let mut pool_size = item.Size()?;
    let pixel = DirectXPixelFormat::B8G8R8A8UIntNormalized;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, pixel, 3, pool_size)?;

    let latest: Arc<Mutex<Option<Latest>>> = Arc::new(Mutex::new(None));
    let handler = {
        let latest = latest.clone();
        TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |p, _| {
            if let Some(p) = p.as_ref() {
                let mut newest = None;
                while let Ok(f) = p.TryGetNextFrame() {
                    newest = Some(f); // older ones are superseded; dropping returns them to the pool
                }
                if let Some(frame) = newest {
                    let content_ns = frame.SystemRelativeTime()?.duration * 100;
                    let size = frame.ContentSize()?;
                    let mut g = latest.lock().unwrap();
                    let seq = g.as_ref().map_or(1, |l| l.seq + 1);
                    *g = Some(Latest { frame, content_ns, size, seq });
                }
            }
            Ok(())
        })
    };
    let token = pool.FrameArrived(&handler)?;
    let session = pool.CreateCaptureSession(&item)?;
    let _ = session.SetIsBorderRequired(false); // Windows 11; older systems keep the yellow border
    session.SetIsCursorCaptureEnabled(cfg.cursor)?;
    // Ask for at most 2x the record rate: less compositor work on high-refresh screens, and the
    // sampled frame is never more than half a frame period stale.
    let _ = session.SetMinUpdateInterval(TimeSpan { duration: (10_000_000 / (cfg.fps as i64 * 2)).max(1) });
    session.StartCapture()?;

    // Wait for the first frame.
    let deadline = now_ns() + 5_000_000_000;
    let mut waited = Ok(true);
    while latest.lock().unwrap().is_none() {
        if now_ns() > deadline {
            waited = Err(anyhow!("no frame from Windows.Graphics.Capture within 5 s"));
            break;
        }
        if stop.load(Ordering::Relaxed) {
            waited = Ok(false);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    eprintln!("[video] first frame after {} ms", (now_ns() - t0) / 1_000_000);
    // Always collect the helpers, so no half-open encoder outlives this function.
    let _ = warmup.join();
    let preopened = preopen.join().ok().map(|m| m.into_inner());
    if !matches!(waited, Ok(true)) {
        if let Some((Ok(e), _)) = preopened {
            let _ = e.finish();
        }
        let _ = std::fs::remove_file(dir.join(segment_name(0)));
        return waited.map(|_| ());
    }

    let first_dims: (u32, u32) = {
        let tex = texture_of(&latest.lock().unwrap().as_ref().unwrap().frame)?;
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut d) };
        (d.Width & !1, d.Height & !1)
    };

    let csv_file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("frames.csv"))?;
    let mut csv = BufWriter::with_capacity(1 << 16, csv_file);
    writeln!(csv, "segment,frame,t,content_t,video_time,new")?;

    let period = 1_000_000_000i64 / cfg.fps as i64;
    let mut seg: u32 = 0;
    let mut enc: Option<Encoder> = None;
    // Segment start is fixed by the first frame actually written (None until then).
    let mut seg_start: Option<i64> = None;
    match preopened {
        Some((Ok(e), ms)) if first_dims == guess && first_dims.0 > 0 => {
            register_segment(seg, &e, mon, shared);
            eprintln!("[video] segment 0: {}x{} {} ({}) opened in parallel in {ms} ms", e.w, e.h, e.name, e.rate_control);
            enc = Some(e);
        }
        other => {
            // Capture size differs from the monitor's (or the early open failed): open it now.
            if let Some((Ok(e), _)) = other {
                let _ = e.finish();
            }
            let _ = std::fs::remove_file(dir.join(segment_name(0)));
            if first_dims.0 > 0 {
                enc = Some(open_segment(&manager, dir, seg, first_dims.0, first_dims.1, cfg, mon, shared)?);
            }
        }
    }
    let mut seg_frame = 0u64;
    let mut last_seq = 0u64;
    // Input overlay (keystrokes / clicks / pad buttons drawn into the video only).
    let mut overlay = match &overlay_rx {
        Some(_) => match OverlayRenderer::new(&device, first_dims.1) {
            Ok(r) => Some((r, OverlayState::new((mon.x, mon.y), first_dims))),
            Err(e) => {
                eprintln!("[video] input overlay disabled: {e:#}");
                None
            }
        },
        None => None,
    };
    let sleeper = Sleeper::new();
    let mut next_tick = now_ns();
    let mut last_flush = now_ns();
    let mut result = Ok(());

    shared.started.store(true, Ordering::SeqCst);
    while !stop.load(Ordering::Relaxed) {
        let now = now_ns();
        if now < next_tick {
            sleeper.sleep_ns(next_tick - now);
            continue;
        }
        let missed = (now - next_tick) / period;
        let tick = next_tick + missed * period;
        next_tick = tick + period;
        if missed > 0 && enc.is_some() {
            shared.dropped.fetch_add(missed as u64, Ordering::Relaxed);
            if let Some(c) = shared.current.lock().unwrap().as_mut() {
                c.dropped_ticks += missed as u64;
            }
        }

        let guard = latest.lock().unwrap();
        let sampled = now_ns(); // when this frame was actually grabbed
        let Some(l) = guard.as_ref() else { continue };
        let tex = match texture_of(&l.frame) {
            Ok(t) => t,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let (w, h) = (desc.Width & !1, desc.Height & !1);
        let (content_ns, seq, content_size) = (l.content_ns, l.seq, l.size);

        // New segment on first frame or when the captured size changed (resolution switch).
        if enc.as_ref().is_none_or(|e| (e.w, e.h) != (w, h)) {
            if let Some(old) = enc.take() {
                finish_segment(old, shared);
                seg += 1;
            }
            match open_segment(&manager, dir, seg, w, h, cfg, mon, shared) {
                Ok(e) => {
                    enc = Some(e);
                    seg_start = None;
                    seg_frame = 0;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        let e = enc.as_ref().unwrap();
        let start = *seg_start.get_or_insert(tick);
        if seg_frame == 0 {
            if let Some(c) = shared.current.lock().unwrap().as_mut() {
                c.first_t = (sampled - t0) as f64 / 1e9;
            }
        }
        let video_ns = tick - start;
        let write_start = now_ns();
        let mut overlay_err = None;
        let written = match (&mut overlay, &overlay_rx) {
            (Some((renderer, state)), Some(rx)) => {
                while let Ok(ev) = rx.try_recv() {
                    state.apply(ev);
                }
                state.resize(w, h);
                if state.prune(sampled) {
                    e.write(&ctx, &tex, video_ns, period, &mut |dst| {
                        if let Err(err) = renderer.draw(dst, state, sampled) {
                            overlay_err = Some(err);
                        }
                        Ok(())
                    })
                } else {
                    e.write(&ctx, &tex, video_ns, period, &mut |_| Ok(()))
                }
            }
            _ => e.write(&ctx, &tex, video_ns, period, &mut |_| Ok(())),
        };
        drop(guard);
        if let Some(err) = overlay_err {
            eprintln!("[video] input overlay disabled after error: {err:#}");
            overlay = None;
        }
        let write_ms = (now_ns() - write_start) as f64 / 1e6;
        if write_ms > 2.0 * period as f64 / 1e6 {
            eprintln!("[video] slow encoder write: {write_ms:.1} ms at t={:.3}", (tick - t0) as f64 / 1e9);
        }

        match written {
            Ok(true) => {
                let is_new = seq != last_seq;
                last_seq = seq;
                let t = (sampled - t0) as f64 / 1e9;
                let _ = writeln!(
                    csv,
                    "{seg},{seg_frame},{t:.6},{:.6},{:.6},{}",
                    (content_ns - t0) as f64 / 1e9,
                    video_ns as f64 / 1e9,
                    is_new as u8
                );
                seg_frame += 1;
                shared.frames.fetch_add(1, Ordering::Relaxed);
                if is_new {
                    shared.new_frames.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(c) = shared.current.lock().unwrap().as_mut() {
                    c.frames += 1;
                    c.new_frames += is_new as u64;
                    c.last_t = t;
                }
            }
            Ok(false) => {
                // Encoder still owns every pooled surface: it is behind, skip this tick.
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                if let Some(c) = shared.current.lock().unwrap().as_mut() {
                    c.dropped_ticks += 1;
                }
            }
            Err(err) => {
                result = Err(err.context("encoding frame"));
                break;
            }
        }

        // Follow content-size changes (e.g. resolution switch) by resizing the capture pool.
        if content_size.Width != pool_size.Width || content_size.Height != pool_size.Height {
            pool_size = content_size;
            pool.Recreate(&winrt_device, pixel, 3, pool_size)?;
        }
        if now - last_flush > 1_000_000_000 {
            let _ = csv.flush();
            last_flush = now;
        }
    }

    let _ = session.Close();
    let _ = pool.RemoveFrameArrived(token);
    latest.lock().unwrap().take();
    let _ = pool.Close();
    if let Some(e) = enc.take() {
        finish_segment(e, shared);
    }
    csv.flush()?;
    result
}

#[allow(clippy::too_many_arguments)]
fn open_segment(
    manager: &IMFDXGIDeviceManager,
    dir: &Path,
    seg: u32,
    w: u32,
    h: u32,
    cfg: &VideoConfig,
    mon: &Monitor,
    shared: &VideoShared,
) -> Result<Encoder> {
    let created = now_ns();
    let e = Encoder::new(manager, &dir.join(segment_name(seg)), w, h, cfg).with_context(|| format!("creating encoder for {w}x{h}"))?;
    eprintln!("[video] segment {seg}: {w}x{h} {} ({}) ready in {} ms", e.name, e.rate_control, (now_ns() - created) / 1_000_000);
    register_segment(seg, &e, mon, shared);
    Ok(e)
}

fn register_segment(seg: u32, e: &Encoder, mon: &Monitor, shared: &VideoShared) {
    *shared.current.lock().unwrap() = Some(SegmentInfo {
        file: segment_name(seg),
        width: e.w,
        height: e.h,
        encoder: format!("{} on {}", e.name, mon.adapter),
        hardware: e.hardware,
        rate_control: e.rate_control.clone(),
        bitrate_kbps: e.bitrate / 1000,
        ..Default::default()
    });
}

/// Moves COM objects between threads. Everything here lives in the multithreaded apartment
/// (Media Foundation and D3D11 objects are free-threaded; the D3D context is multithread-protected).
struct Mta<T>(T);
unsafe impl<T> Send for Mta<T> {}
impl<T> Mta<T> {
    fn into_inner(self) -> T {
        self.0
    }
}

fn spawn_mta<A: 'static, T: 'static>(args: A, f: fn(A) -> T) -> JoinHandle<Mta<T>> {
    let args = Mta(args);
    std::thread::spawn(move || {
        let args = args.into_inner();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        Mta(f(args))
    })
}

fn blank_texture(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    tex.ok_or_else(|| anyhow!("CreateTexture2D returned nothing"))
}

fn finish_segment(enc: Encoder, shared: &VideoShared) {
    let fin = enc.finish();
    let mut cur = shared.current.lock().unwrap().take().unwrap_or_default();
    if let Err(e) = fin {
        cur.rate_control = format!("{} (finalize failed: {e})", cur.rate_control);
    }
    shared.segments.lock().unwrap().push(cur);
}

// ---------------------------------------------------------------------------------------------
// Media Foundation encoder
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum RateMode {
    Quality,
    Vbr,
}

struct Encoder {
    writer: IMFSinkWriter,
    stream: u32,
    alloc: IMFVideoSampleAllocatorEx,
    w: u32,
    h: u32,
    name: String,
    hardware: bool,
    rate_control: String,
    bitrate: u32,
}

/// Bits per second for a given quality when the encoder needs a bitrate (VBR mode / cap).
pub fn bitrate_for(w: u32, h: u32, fps: u32, quality: u32, codec: Codec) -> u32 {
    let q = quality.clamp(1, 100) as f64 / 100.0;
    let bpp = 0.02 + 0.20 * q * q; // bits per pixel per frame
    let fps = fps as f64;
    let fps_eff = fps.min(30.0) + (fps - 30.0).max(0.0) * 0.5; // more frames -> fewer bits each
    let mut bps = w as f64 * h as f64 * fps_eff * bpp;
    if codec == Codec::Hevc {
        bps *= 0.7;
    }
    bps.clamp(1e6, 150e6) as u32
}

fn attrs(n: u32) -> Result<IMFAttributes> {
    let mut a = None;
    unsafe { MFCreateAttributes(&mut a, n)? };
    a.ok_or_else(|| anyhow!("MFCreateAttributes"))
}

fn video_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        Ok(t)
    }
}

impl Encoder {
    fn new(mgr: &IMFDXGIDeviceManager, path: &Path, w: u32, h: u32, cfg: &VideoConfig) -> Result<Self> {
        let modes: &[RateMode] = if cfg.bitrate_mbps.is_some() { &[RateMode::Vbr] } else { &[RateMode::Quality, RateMode::Vbr] };
        let mut last = None;
        // Fragmented MP4 first (survives crashes); plain MP4 if the sink refuses the codec.
        for fragmented in [true, false] {
            for &mode in modes {
                match Self::try_new(mgr, path, w, h, cfg, mode, fragmented) {
                    Ok(e) => return Ok(e),
                    Err(e) => {
                        let _ = std::fs::remove_file(path);
                        last = Some(e);
                    }
                }
            }
        }
        Err(last.unwrap())
    }

    fn try_new(mgr: &IMFDXGIDeviceManager, path: &Path, w: u32, h: u32, cfg: &VideoConfig, mode: RateMode, fragmented: bool) -> Result<Self> {
        unsafe {
            let a = attrs(4)?;
            a.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            a.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, mgr)?;
            let container = if fragmented { MFTranscodeContainerType_FMPEG4 } else { MFTranscodeContainerType_MPEG4 };
            a.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &container)?;
            a.SetUINT32(&MF_LOW_LATENCY, 1)?;
            let url = wide(&path.to_string_lossy());
            let writer = MFCreateSinkWriterFromURL(PCWSTR(url.as_ptr()), None, &a).context("MFCreateSinkWriterFromURL")?;

            let bitrate = match cfg.bitrate_mbps {
                Some(m) => (m * 1e6).clamp(1e5, 500e6) as u32,
                None => bitrate_for(w, h, cfg.fps, cfg.quality, cfg.codec),
            };
            let subtype = match cfg.codec {
                Codec::H264 => MFVideoFormat_H264,
                Codec::Hevc => MFVideoFormat_HEVC,
            };
            let out = video_type(&subtype, w, h, cfg.fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            let profile = match cfg.codec {
                Codec::H264 => eAVEncH264VProfile_High.0 as u32,
                Codec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            let stream = writer.AddStream(&out).context("AddStream (codec not supported?)")?;
            let input = video_type(&MFVideoFormat_ARGB32, w, h, cfg.fps)?;

            let p = attrs(6)?;
            match mode {
                RateMode::Quality => {
                    p.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_Quality.0 as u32)?;
                    p.SetUINT32(&CODECAPI_AVEncCommonQuality, cfg.quality.clamp(1, 100))?;
                }
                RateMode::Vbr => {
                    p.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32)?;
                    p.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, bitrate)?;
                }
            }
            p.SetUINT32(&CODECAPI_AVEncMPVGOPSize, cfg.fps * 2)?;
            p.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0)?;
            writer.SetInputMediaType(stream, &input, &p).context("SetInputMediaType")?;
            writer.BeginWriting().context("BeginWriting")?;

            let mut raw = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
            let alloc = IMFVideoSampleAllocatorEx::from_raw(raw);
            alloc.SetDirectXManager(mgr)?;
            let aa = attrs(2)?;
            aa.SetUINT32(&MF_SA_D3D11_BINDFLAGS, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32)?;
            alloc.InitializeSampleAllocatorEx(4, 16, &aa, &input)?;

            let (name, hardware) = encoder_identity(&writer, stream);
            let mut rate_control = match mode {
                RateMode::Quality => format!("quality {}", cfg.quality),
                RateMode::Vbr => format!("vbr {} kbps", bitrate / 1000),
            };
            if !fragmented {
                rate_control.push_str(", plain mp4 (not crash-safe: fragmented mp4 refused this codec)");
            }
            Ok(Self { writer, stream, alloc, w, h, name, hardware, rate_control, bitrate })
        }
    }

    /// Ok(false) = no free surface (encoder behind); the caller counts a dropped tick.
    /// `post` runs on the encoder's copy of the frame before it is submitted (overlay drawing).
    fn write(
        &self,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        time_ns: i64,
        dur_ns: i64,
        post: &mut dyn FnMut(&ID3D11Texture2D) -> Result<()>,
    ) -> Result<bool> {
        unsafe {
            let sample = match self.alloc.AllocateSample() {
                Ok(s) => s,
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            let buffer = sample.GetBufferByIndex(0)?;
            let dxgi: IMFDXGIBuffer = buffer.cast()?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let dst = ID3D11Texture2D::from_raw(raw);
            let sub = dxgi.GetSubresourceIndex()?;
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: self.w, bottom: self.h, back: 1 };
            ctx.CopySubresourceRegion(&dst, sub, 0, 0, 0, src, 0, Some(&bx));
            post(&dst)?;
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(b2.GetContiguousLength()?)?;
            }
            sample.SetSampleTime(time_ns / 100)?;
            sample.SetSampleDuration(dur_ns / 100)?;
            self.writer.WriteSample(self.stream, &sample)?;
            Ok(true)
        }
    }

    fn finish(self) -> Result<()> {
        unsafe { self.writer.Finalize()? };
        Ok(())
    }
}

/// Friendly name of the encoder MFT the Sink Writer picked, and whether it is hardware.
fn encoder_identity(writer: &IMFSinkWriter, stream: u32) -> (String, bool) {
    unsafe {
        let mut raw = std::ptr::null_mut();
        if writer.GetServiceForStream(stream, &GUID::zeroed(), &IMFTransform::IID, &mut raw).is_err() || raw.is_null() {
            return ("unknown".into(), false);
        }
        let mft = IMFTransform::from_raw(raw);
        let Ok(a) = mft.GetAttributes() else { return ("unknown".into(), false) };
        let hardware = a.GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute).is_ok();
        let name = match a.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) {
            Ok(len) => {
                let mut buf = vec![0u16; len as usize + 1];
                match a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None) {
                    Ok(()) => crate::util::from_wide(&buf),
                    Err(_) => "unknown".into(),
                }
            }
            Err(_) => if hardware { "hardware encoder".into() } else { "Microsoft software encoder".into() },
        };
        (name, hardware)
    }
}
