//! On-screen recording indicators (never in the video):
//! * a floating "● REC 00:01:23 | ■ Stop" pill at the bottom-right of the recorded monitor;
//! * red viewfinder corner brackets marking the monitor being recorded (click-through).
//!
//! * Excluded from capture (WDA_EXCLUDEFROMCAPTURE): it never appears in the video.
//! * Never takes focus (WS_EX_NOACTIVATE + MA_NOACTIVATE): clicking it does not pull the game or
//!   app you are recording out of the foreground.
//! * Per-pixel-alpha layered window drawn with Direct2D: crisp and anti-aliased at any DPI.

use crate::clock::now_ns;
use crate::displays::Monitor;
use anyhow::Result;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Vector2;

const WM_MOUSELEAVE: u32 = 0x02A3;

pub struct StopButton {
    tid: Arc<AtomicU32>,
    saving: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StopButton {
    /// `clicked` is set when the user presses Stop. `button` / `border` choose what is shown.
    pub fn spawn(mon: &Monitor, t0: i64, clicked: Arc<AtomicBool>, button: bool, border: bool) -> Self {
        let tid = Arc::new(AtomicU32::new(0));
        let saving = Arc::new(AtomicBool::new(false));
        let handle = {
            let (tid, saving, mon) = (tid.clone(), saving.clone(), mon.clone());
            std::thread::Builder::new()
                .name("stop-button".into())
                .spawn(move || {
                    tid.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
                    if let Err(e) = run(&mon, t0, clicked, saving, button, border) {
                        eprintln!("[stop-button] {e:#}");
                    }
                })
                .ok()
        };
        Self { tid, saving, handle }
    }

    /// Show "Saving..." while files are finalized.
    pub fn set_saving(&self) {
        self.saving.store(true, Ordering::SeqCst);
    }

    pub fn close(mut self) {
        let tid = self.tid.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Ui {
    hwnd: HWND,
    pos: POINT,
    size: SIZE,
    scale: f32,
    t0: i64,
    hover: bool,
    tracking: bool,
    clicked: Arc<AtomicBool>,
    saving: Arc<AtomicBool>,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    dwrite: IDWriteFactory,
    font: IDWriteTextFormat,
    memdc: HDC,
    bitmap: HBITMAP,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn run(mon: &Monitor, t0: i64, clicked: Arc<AtomicBool>, saving: Arc<AtomicBool>, button: bool, border: bool) -> Result<()> {
    unsafe {
        let corners = if border { make_corners(mon).unwrap_or_else(|e| {
            eprintln!("[border] {e:#}");
            vec![]
        }) } else { vec![] };
        if button {
            make_button(mon, t0, clicked, saving)?;
        }
        // Thread timer: keep everything above other always-on-top windows (e.g. the taskbar).
        SetTimer(None, 0, 1000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TIMER && msg.hwnd.0.is_null() {
                let mut wins: Vec<HWND> = corners.iter().map(|c| c.hwnd).collect();
                UI.with(|u| {
                    if let Some(ui) = u.borrow().as_ref() {
                        wins.push(ui.hwnd);
                    }
                });
                for w in wins {
                    let _ = SetWindowPos(w, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
                }
                continue;
            }
            DispatchMessageW(&msg);
        }
        UI.with(|u| {
            if let Some(ui) = u.borrow_mut().take() {
                let _ = DestroyWindow(ui.hwnd);
                let _ = DeleteDC(ui.memdc);
                let _ = DeleteObject(ui.bitmap.into());
            }
        });
        for c in corners {
            let _ = DestroyWindow(c.hwnd);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Viewfinder corners
// ---------------------------------------------------------------------------------------------

struct Corner {
    hwnd: HWND,
}

unsafe extern "system" fn corner_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// BGRA, premultiplied, for one L-shaped bracket of `len` x `len` pixels and bar width `t`.
/// `corner`: 0 top-left, 1 top-right, 2 bottom-left, 3 bottom-right.
pub fn corner_pixels(len: usize, t: usize, corner: u8) -> Vec<u8> {
    const RED: [u8; 4] = [0x35, 0x39, 0xE5, 0xFF]; // #E53935
    const EDGE: [u8; 4] = [0, 0, 0, 0x50]; // faint dark inner edge: visible on red/white content
    let mut px = vec![0u8; len * len * 4];
    for y in 0..len {
        for x in 0..len {
            // Work in top-left orientation, then mirror.
            let (fx, fy) = match corner {
                0 => (x, y),
                1 => (len - 1 - x, y),
                2 => (x, len - 1 - y),
                _ => (len - 1 - x, len - 1 - y),
            };
            let c = if fy < t || fx < t {
                Some(RED)
            } else if (fy == t && fx < len) || (fx == t && fy < len) {
                Some(EDGE)
            } else {
                None
            };
            if let Some(c) = c {
                px[(y * len + x) * 4..][..4].copy_from_slice(&c);
            }
        }
    }
    px
}

fn make_corners(mon: &Monitor) -> Result<Vec<Corner>> {
    unsafe {
        let hmon = mon.hmonitor();
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(hmon, &mut mi);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let scale = dx as f32 / 96.0;
        let len = (48.0 * scale).round() as i32;
        let t = (2.0 * scale).round().max(1.0) as usize; // bracket thickness: 2 px at 100% scaling
        let r = mi.rcMonitor;

        let hinst = GetModuleHandleW(None)?;
        let class = w!("screenrec_border_corner");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(corner_wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let positions = [
            (r.left, r.top),
            (r.right - len, r.top),
            (r.left, r.bottom - len),
            (r.right - len, r.bottom - len),
        ];
        let screen = GetDC(None);
        let mut out = vec![];
        for (i, (x, y)) in positions.into_iter().enumerate() {
            let hwnd = CreateWindowExW(
                // Click-through (TRANSPARENT), never focused, not in Alt+Tab or the taskbar.
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class, w!("screenrec - recording"), WS_POPUP,
                x, y, len, len, None, None, Some(hinst.into()), None,
            )?;
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: len,
                    biHeight: -len,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let memdc = CreateCompatibleDC(Some(screen));
            let bitmap = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let old = SelectObject(memdc, bitmap.into());
            let px = corner_pixels(len as usize, t, i as u8);
            std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u8, px.len());
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            let (pos, size, src) = (POINT { x, y }, SIZE { cx: len, cy: len }, POINT { x: 0, y: 0 });
            let _ = UpdateLayeredWindow(hwnd, None, Some(&pos), Some(&size), Some(memdc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
            // The window keeps its own copy of the bitmap once updated.
            SelectObject(memdc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memdc);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            out.push(Corner { hwnd });
        }
        ReleaseDC(None, screen);
        Ok(out)
    }
}

// ---------------------------------------------------------------------------------------------
// Stop button
// ---------------------------------------------------------------------------------------------

fn make_button(mon: &Monitor, t0: i64, clicked: Arc<AtomicBool>, saving: Arc<AtomicBool>) -> Result<()> {
    let hwnd = create_button(mon, t0, clicked, saving)?;
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, 250, None);
    }
    Ok(())
}

/// Render the Stop pill (without showing it) onto a grey backdrop and save it as PNG.
/// The real one is excluded from capture, so screenshots cannot show it.
pub fn preview_png(mon: &Monitor, elapsed_s: i64, path: &std::path::Path) -> Result<()> {
    // Render while the blinking REC dot is lit.
    while (now_ns() / 500_000_000) % 2 != 0 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let hwnd = create_button(mon, now_ns() - elapsed_s * 1_000_000_000, Arc::default(), Arc::default())?;
    let bgra = UI.with(|u| {
        let u = u.borrow();
        let ui = u.as_ref().unwrap();
        let (w, h) = (ui.size.cx as usize, ui.size.cy as usize);
        let mut bgra = vec![0u8; w * h * 4];
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            GetDIBits(ui.memdc, ui.bitmap, 0, h as u32, Some(bgra.as_mut_ptr().cast()), &bmi as *const _ as *mut _, DIB_RGB_COLORS);
        }
        (w, h, bgra)
    });
    UI.with(|u| *u.borrow_mut() = None);
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    let (w, h, bgra) = bgra;
    let bg = [0x5a_u8, 0x62, 0x70];
    let mut bgr = vec![0u8; w * h * 3];
    for i in 0..w * h {
        let a = bgra[i * 4 + 3] as u32;
        for c in 0..3 {
            bgr[i * 3 + c] = (bgra[i * 4 + c] as u32 + bg[c] as u32 * (255 - a) / 255).min(255) as u8;
        }
    }
    crate::frame::write_png(path, w as u32, h as u32, &bgr)
}

/// Create the pill window (hidden) and draw it once.
fn create_button(mon: &Monitor, t0: i64, clicked: Arc<AtomicBool>, saving: Arc<AtomicBool>) -> Result<HWND> {
    unsafe {
        let hmon = mon.hmonitor();
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(hmon, &mut mi);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let scale = dx as f32 / 96.0;
        let size = SIZE { cx: (232.0 * scale) as i32, cy: (56.0 * scale) as i32 };
        let wa = mi.rcWork;
        let pos = POINT { x: wa.right - size.cx - (12.0 * scale) as i32, y: wa.bottom - size.cy - (12.0 * scale) as i32 };

        let hinst = GetModuleHandleW(None)?;
        let class = w!("screenrec_stop_button");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc); // fails harmlessly if already registered in this process
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("screenrec - stop recording"),
            WS_POPUP,
            pos.x, pos.y, size.cx, size.cy,
            None, None, Some(hinst.into()), None,
        )?;
        // Keep it out of every capture, including our own video.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        // 32-bit top-down DIB that Direct2D renders into; UpdateLayeredWindow composites it.
        let screen = GetDC(None);
        let memdc = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
        SelectObject(memdc, bitmap.into());
        ReleaseDC(None, screen);

        let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let rt = factory.CreateDCRenderTarget(&props)?;
        let brush = rt.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)?;
        let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let font = dwrite.CreateTextFormat(
            w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL, 15.0 * scale, w!("en-us"),
        )?;

        UI.with(|u| {
            *u.borrow_mut() = Some(Ui {
                hwnd, pos, size, scale, t0, hover: false, tracking: false, clicked, saving,
                rt, brush, dwrite, font, memdc, bitmap,
            })
        });
        redraw();
        Ok(hwnd)
    }
}

fn text(ui: &Ui, s: &str, x: f32, cy: f32, c: D2D1_COLOR_F) -> f32 {
    unsafe {
        let w: Vec<u16> = s.encode_utf16().collect();
        let Ok(layout) = ui.dwrite.CreateTextLayout(&w, &ui.font, 1000.0, 100.0) else { return 0.0 };
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = layout.GetMetrics(&mut m);
        ui.brush.SetColor(&c);
        ui.rt.DrawTextLayout(Vector2 { x, y: cy - m.height / 2.0 }, &layout, &ui.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
        m.width
    }
}

fn redraw() {
    UI.with(|u| {
        let u = u.borrow();
        let Some(ui) = u.as_ref() else { return };
        let s = ui.scale;
        let (w, h) = (ui.size.cx as f32, ui.size.cy as f32);
        let saving = ui.saving.load(Ordering::Relaxed) || ui.clicked.load(Ordering::Relaxed);
        let elapsed = ((now_ns() - ui.t0) / 1_000_000_000).max(0);
        let blink_on = (now_ns() / 500_000_000) % 2 == 0;
        unsafe {
            let rect = RECT { left: 0, top: 0, right: ui.size.cx, bottom: ui.size.cy };
            if ui.rt.BindDC(ui.memdc, &rect).is_err() {
                return;
            }
            ui.rt.BeginDraw();
            ui.rt.Clear(Some(&color(0.0, 0.0, 0.0, 0.0)));
            let m = 6.0 * s;
            let pill = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: m, top: m, right: w - m, bottom: h - m },
                radiusX: (h - 2.0 * m) / 2.0,
                radiusY: (h - 2.0 * m) / 2.0,
            };
            // Soft shadow, body, hairline border.
            for (grow, a) in [(4.0, 0.06), (2.5, 0.10), (1.0, 0.16)] {
                let g = grow * s;
                let sh = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: m - g, top: m - g + s, right: w - m + g, bottom: h - m + g + s },
                    radiusX: pill.radiusX + g,
                    radiusY: pill.radiusY + g,
                };
                ui.brush.SetColor(&color(0.0, 0.0, 0.0, a));
                ui.rt.FillRoundedRectangle(&sh, &ui.brush);
            }
            ui.brush.SetColor(&color(0.09, 0.09, 0.10, 0.96));
            ui.rt.FillRoundedRectangle(&pill, &ui.brush);
            ui.brush.SetColor(&color(1.0, 1.0, 1.0, 0.14));
            ui.rt.DrawRoundedRectangle(&pill, &ui.brush, 1.0 * s, None);

            let cy = h / 2.0;
            // Status dot + label.
            let dot = D2D1_ELLIPSE { point: Vector2 { x: m + 20.0 * s, y: cy }, radiusX: 6.0 * s, radiusY: 6.0 * s };
            let dot_c = if saving { color(0.95, 0.65, 0.15, 1.0) } else { color(0.93, 0.17, 0.17, if blink_on { 1.0 } else { 0.35 }) };
            ui.brush.SetColor(&dot_c);
            ui.rt.FillEllipse(&dot, &ui.brush);
            let label = if saving {
                "Saving...".to_string()
            } else {
                format!("REC {:02}:{:02}:{:02}", elapsed / 3600, (elapsed / 60) % 60, elapsed % 60)
            };
            text(ui, &label, m + 34.0 * s, cy, color(1.0, 1.0, 1.0, 0.95));

            // Stop segment.
            if !saving {
                let b = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: w - m - 84.0 * s, top: m + 6.0 * s, right: w - m - 6.0 * s, bottom: h - m - 6.0 * s },
                    radiusX: (h - 2.0 * m - 12.0 * s) / 2.0,
                    radiusY: (h - 2.0 * m - 12.0 * s) / 2.0,
                };
                ui.brush.SetColor(&if ui.hover { color(0.96, 0.27, 0.27, 1.0) } else { color(0.82, 0.15, 0.15, 1.0) });
                ui.rt.FillRoundedRectangle(&b, &ui.brush);
                let sq = 9.0 * s;
                let sx = b.rect.left + 14.0 * s;
                let sqr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: sx, top: cy - sq / 2.0, right: sx + sq, bottom: cy + sq / 2.0 },
                    radiusX: 1.5 * s,
                    radiusY: 1.5 * s,
                };
                ui.brush.SetColor(&color(1.0, 1.0, 1.0, 1.0));
                ui.rt.FillRoundedRectangle(&sqr, &ui.brush);
                text(ui, "Stop", sx + sq + 8.0 * s, cy, color(1.0, 1.0, 1.0, 1.0));
            }
            if ui.rt.EndDraw(None, None).is_err() {
                return;
            }
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            let src = POINT { x: 0, y: 0 };
            let _ = UpdateLayeredWindow(ui.hwnd, None, Some(&ui.pos), Some(&ui.size), Some(ui.memdc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            unsafe {
                if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let start_tracking = UI.with(|u| {
                let mut u = u.borrow_mut();
                let ui = u.as_mut()?;
                let changed = !ui.hover;
                ui.hover = true;
                let track = !ui.tracking;
                ui.tracking = true;
                Some((changed, track))
            });
            if let Some((changed, track)) = start_tracking {
                if track {
                    let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut t);
                    }
                }
                if changed {
                    redraw();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            UI.with(|u| {
                if let Some(ui) = u.borrow_mut().as_mut() {
                    ui.hover = false;
                    ui.tracking = false;
                }
            });
            redraw();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            UI.with(|u| {
                if let Some(ui) = u.borrow().as_ref() {
                    ui.clicked.store(true, Ordering::SeqCst);
                }
            });
            redraw();
            LRESULT(0)
        }
        WM_TIMER => {
            redraw();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod tests {
    use super::corner_pixels;
    #[test]
    fn corner_shapes() {
        let (len, t) = (12usize, 3usize);
        let a = |px: &Vec<u8>, x: usize, y: usize| px[(y * len + x) * 4 + 3];
        let tl = corner_pixels(len, t, 0);
        assert_eq!(a(&tl, 0, 0), 255); // corner itself is red
        assert_eq!(a(&tl, len - 1, 1), 255); // top bar reaches the far end
        assert_eq!(a(&tl, 1, len - 1), 255); // left bar reaches the bottom
        assert_eq!(a(&tl, len - 1, len - 1), 0); // inside is transparent
        let br = corner_pixels(len, t, 3);
        assert_eq!(a(&br, len - 1, len - 1), 255);
        assert_eq!(a(&br, 0, 0), 0);
    }
}
