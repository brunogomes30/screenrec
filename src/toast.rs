//! screenrec's own toast (replaces Windows notifications for the tray app).
//!
//! A dark rounded card bottom-right above the taskbar, same style as the Stop pill: fades in,
//! stays a few seconds (paused while hovered or while you type), fades out. Makes no sound and is
//! excluded from screen capture.
//!
//! * × (top-right) or right-click: close.
//! * Click on the card: run its action (e.g. open the recording folder) and close.
//! * Optional name field (`show_with_name`): prefilled and selected; click it and type. There is no
//!   Save button: whatever is in the field is committed when the toast closes in any way (×,
//!   Enter, clicking elsewhere, clicking the card). Esc reverts and closes.
//!
//! The toast never takes focus until you click its name field. Must be used from a thread with a
//! message loop that calls TranslateMessage (the tray's UI thread).

use anyhow::Result;
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Instant;
use windows::core::{w, BOOL};
use windows::Win32::Foundation::{COLORREF, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::Vector2;

const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_ANIM: usize = 1;
const FADE_IN_MS: f32 = 160.0;
const FADE_OUT_MS: f32 = 260.0;
const BLINK_MS: u128 = 530;
const MAX_NAME: usize = 120;
const CF_UNICODETEXT: u32 = 13;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Recording,
    Saved,
    Error,
}

/// Called with the field's final text when a renamable toast closes with a changed name.
/// Returns the (possibly new) path the toast's click action should open.
pub type Commit = Box<dyn FnOnce(String) -> Option<PathBuf>>;

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    In,
    Hold,
    Out,
}

struct NameField {
    text: Vec<char>,
    original: String,
    caret: usize,
    all_selected: bool,
    focused: bool,
    rect: RECT,
    scroll: f32,
    blink_start: Instant,
    blink_on: bool,
    commit: Option<Commit>,
    pending_high: Option<u16>,
}

impl NameField {
    fn value(&self) -> String {
        self.text.iter().collect()
    }
    fn dirty(&self) -> bool {
        self.value().trim() != self.original.trim()
    }
    fn utf16_pos(&self, chars: usize) -> u32 {
        self.text[..chars.min(self.text.len())].iter().map(|c| c.len_utf16() as u32).sum()
    }
    fn char_pos(&self, utf16: u32) -> usize {
        let mut acc = 0u32;
        for (i, c) in self.text.iter().enumerate() {
            if acc >= utf16 {
                return i;
            }
            acc += c.len_utf16() as u32;
        }
        self.text.len()
    }
    fn insert(&mut self, s: &str) {
        if self.all_selected {
            self.text.clear();
            self.caret = 0;
            self.all_selected = false;
        }
        for c in s.chars().filter(|c| allowed(*c)) {
            if self.text.len() >= MAX_NAME {
                break;
            }
            self.text.insert(self.caret, c);
            self.caret += 1;
        }
    }
}

/// Characters Windows allows in a folder name.
fn allowed(c: char) -> bool {
    !c.is_control() && !matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

struct Toast {
    hwnd: HWND,
    visible: bool,
    kind: Kind,
    title: String,
    body: String,
    open: Option<PathBuf>,
    field: Option<NameField>,
    hold_ms: f32,
    phase: Phase,
    phase_start: Instant,
    hover: bool,
    close_hover: bool,
    close_rect: RECT,
    mouse: (i32, i32),
    tracking: bool,
    scale: f32,
    pos: POINT,
    size: SIZE,
    memdc: HDC,
    bitmap: Option<HBITMAP>,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    dwrite: IDWriteFactory,
    title_fmt: IDWriteTextFormat,
    body_fmt: IDWriteTextFormat,
    name_fmt: IDWriteTextFormat,
    glyph_fmt: IDWriteTextFormat,
}

thread_local! {
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
}

fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn inside(r: &RECT, (x, y): (i32, i32)) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

// ---------------------------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------------------------

/// Show (or replace) the toast. `open` is launched when the card is clicked.
pub fn show(kind: Kind, title: &str, body: &str, open: Option<PathBuf>) {
    show_any(kind, title, body, open, None);
}

/// Like `show`, plus a name field prefilled with `name`; `commit` receives the edited name when
/// the toast closes (only if it changed).
pub fn show_with_name(kind: Kind, title: &str, body: &str, open: Option<PathBuf>, name: &str, commit: Commit) {
    let field = NameField {
        text: name.chars().collect(),
        original: name.to_string(),
        caret: name.chars().count(),
        all_selected: true,
        focused: false,
        rect: RECT::default(),
        scroll: 0.0,
        blink_start: Instant::now(),
        blink_on: true,
        commit: Some(commit),
        pending_high: None,
    };
    show_any(kind, title, body, open, Some(field));
}

fn show_any(kind: Kind, title: &str, body: &str, open: Option<PathBuf>, field: Option<NameField>) {
    // A toast being edited is committed before it is replaced.
    close(false);
    if let Err(e) = show_inner(kind, title, body, open, field) {
        eprintln!("[toast] {e:#}");
    }
}

fn show_inner(kind: Kind, title: &str, body: &str, open: Option<PathBuf>, field: Option<NameField>) -> Result<()> {
    if TOAST.with(|t| t.borrow().is_none()) {
        let t = create()?;
        TOAST.with(|cell| *cell.borrow_mut() = Some(t));
    }
    let hwnd = TOAST.with(|cell| -> Result<HWND> {
        let mut b = cell.borrow_mut();
        let t = b.as_mut().unwrap();
        t.kind = kind;
        t.title = title.to_string();
        t.body = body.to_string();
        t.open = open;
        t.hold_ms = if kind == Kind::Error || field.is_some() { 8000.0 } else { 4200.0 };
        t.field = field;
        t.visible = true;
        t.phase = Phase::In;
        t.phase_start = Instant::now();
        layout_and_render(t)?;
        present(t, 0.0);
        Ok(t.hwnd)
    })?;
    // Outside the borrow: these can synchronously re-enter wndproc.
    unsafe {
        set_activatable(hwnd, false);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        SetTimer(Some(hwnd), TIMER_ANIM, 15, None);
    }
    Ok(())
}

/// Close the toast if visible: commit an edited name, then (optionally) run the click action.
fn close(open_requested: bool) {
    let action = TOAST.with(|c| {
        let mut b = c.try_borrow_mut().ok()?;
        let t = b.as_mut()?;
        if !t.visible {
            return None;
        }
        t.visible = false;
        t.hover = false;
        t.close_hover = false;
        t.tracking = false;
        let commit = t.field.take().and_then(|mut f| {
            let dirty = f.dirty();
            let text = f.value().trim().to_string();
            f.commit.take().filter(|_| dirty).map(|c| (c, text))
        });
        let open = if open_requested { t.open.clone() } else { None };
        Some((t.hwnd, commit, open))
    });
    let Some((hwnd, commit, mut open)) = action else { return };
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_ANIM);
        let _ = ShowWindow(hwnd, SW_HIDE);
        set_activatable(hwnd, false);
    }
    if let Some((f, text)) = commit {
        let new_path = f(text);
        if open.is_some() {
            open = new_path.or(open);
        }
    }
    if let Some(p) = open {
        crate::tray::open_path(&p);
    }
}

/// The toast must not steal focus, except while you are typing in its name field.
unsafe fn set_activatable(hwnd: HWND, on: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let na = WS_EX_NOACTIVATE.0 as isize;
        let new = if on { ex & !na } else { ex | na };
        if new != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Window + rendering
// ---------------------------------------------------------------------------------------------

fn create() -> Result<Toast> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = w!("screenrec_toast");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class, w!("screenrec"), WS_POPUP,
            0, 0, 1, 1, None, None, Some(hinst.into()), None,
        )?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let scale = dx as f32 / 96.0;

        let screen = GetDC(None);
        let memdc = CreateCompatibleDC(Some(screen));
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
        let fmt = |family, weight, size: f32| {
            dwrite.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size * scale, w!("en-us"))
        };
        let title_fmt = fmt(w!("Segoe UI"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 14.5)?;
        let body_fmt = fmt(w!("Segoe UI"), DWRITE_FONT_WEIGHT_NORMAL, 12.5)?;
        let name_fmt = fmt(w!("Segoe UI"), DWRITE_FONT_WEIGHT_NORMAL, 13.0)?;
        name_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let glyph_fmt = fmt(w!("Segoe UI Symbol"), DWRITE_FONT_WEIGHT_BOLD, 14.0)?;
        glyph_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        glyph_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        Ok(Toast {
            hwnd, visible: false, kind: Kind::Saved, title: String::new(), body: String::new(), open: None, field: None,
            hold_ms: 4000.0, phase: Phase::In, phase_start: Instant::now(), hover: false, close_hover: false,
            close_rect: RECT::default(), mouse: (-1, -1), tracking: false, scale, pos: POINT::default(),
            size: SIZE::default(), memdc, bitmap: None, rt, brush, dwrite, title_fmt, body_fmt, name_fmt, glyph_fmt,
        })
    }
}

fn text_layout(t: &Toast, s: &str, fmt: &IDWriteTextFormat, max_w: f32) -> Result<(IDWriteTextLayout, DWRITE_TEXT_METRICS)> {
    unsafe {
        let w: Vec<u16> = s.encode_utf16().collect();
        let l = t.dwrite.CreateTextLayout(&w, fmt, max_w, 1000.0)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        l.GetMetrics(&mut m)?;
        Ok((l, m))
    }
}

/// Size the card to its content, place it bottom-right of the primary work area, draw it.
fn layout_and_render(t: &mut Toast) -> Result<()> {
    let s = t.scale;
    let width = 344.0 * s;
    let (pad, icon, gap, margin) = (16.0 * s, 30.0 * s, 12.0 * s, 8.0 * s);
    let close_d = 24.0 * s;
    let text_x = margin + pad + icon + gap;
    let text_w = width - text_x - margin - 8.0 * s - close_d - 4.0 * s;
    let (field_gap, field_h) = (10.0 * s, 30.0 * s);
    let (tl, tm) = text_layout(t, &t.title, &t.title_fmt, text_w)?;
    let (bl, bm) = text_layout(t, &t.body, &t.body_fmt, text_w)?;
    let mut content_h = tm.height + if t.body.is_empty() { 0.0 } else { 3.0 * s + bm.height };
    if t.field.is_some() {
        content_h += field_gap + field_h;
    }
    let content_h = content_h.max(icon);
    let height = content_h + 2.0 * pad + 2.0 * margin;
    let size = SIZE { cx: width.ceil() as i32, cy: height.ceil() as i32 };

    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(hmon, &mut mi);
        let wa = mi.rcWork;
        t.pos = POINT { x: wa.right - size.cx - (4.0 * s) as i32, y: wa.bottom - size.cy - (4.0 * s) as i32 };

        if size.cx != t.size.cx || size.cy != t.size.cy || t.bitmap.is_none() {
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
            let bmp = CreateDIBSection(Some(t.memdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            SelectObject(t.memdc, bmp.into());
            if let Some(old) = t.bitmap.replace(bmp) {
                let _ = DeleteObject(old.into());
            }
            t.size = size;
        }

        let rect = RECT { left: 0, top: 0, right: size.cx, bottom: size.cy };
        t.rt.BindDC(t.memdc, &rect)?;
        t.rt.BeginDraw();
        t.rt.Clear(Some(&color(0.0, 0.0, 0.0, 0.0)));
        let (w, h) = (size.cx as f32, size.cy as f32);
        let card = D2D_RECT_F { left: margin, top: margin, right: w - margin, bottom: h - margin };
        let radius = 10.0 * s;
        for (grow, a) in [(5.0, 0.05), (3.0, 0.09), (1.0, 0.16)] {
            let g = grow * s;
            let sh = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: card.left - g, top: card.top - g + s, right: card.right + g, bottom: card.bottom + g + s },
                radiusX: radius + g,
                radiusY: radius + g,
            };
            t.brush.SetColor(&color(0.0, 0.0, 0.0, a));
            t.rt.FillRoundedRectangle(&sh, &t.brush);
        }
        let over_card = t.hover && !t.close_hover && !t.field.as_ref().is_some_and(|f| inside(&f.rect, t.mouse));
        let rr = D2D1_ROUNDED_RECT { rect: card, radiusX: radius, radiusY: radius };
        t.brush.SetColor(&if over_card && t.open.is_some() { color(0.13, 0.13, 0.15, 0.97) } else { color(0.09, 0.09, 0.10, 0.96) });
        t.rt.FillRoundedRectangle(&rr, &t.brush);
        t.brush.SetColor(&color(1.0, 1.0, 1.0, 0.14));
        t.rt.DrawRoundedRectangle(&rr, &t.brush, 1.0 * s, None);

        // Icon: coloured disc with a glyph.
        let (accent, glyph) = match t.kind {
            Kind::Recording => (color(0.90, 0.22, 0.21, 1.0), "●"),
            Kind::Saved => (color(0.18, 0.70, 0.40, 1.0), "✓"),
            Kind::Error => (color(0.95, 0.58, 0.16, 1.0), "!"),
        };
        let cx = margin + pad + icon / 2.0;
        let cy = margin + pad + icon / 2.0;
        t.brush.SetColor(&accent);
        t.rt.FillEllipse(&D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: icon / 2.0, radiusY: icon / 2.0 }, &t.brush);
        let (gl, _) = text_layout(t, glyph, &t.glyph_fmt, icon)?;
        let _ = gl.SetMaxHeight(icon);
        t.brush.SetColor(&color(1.0, 1.0, 1.0, 1.0));
        t.rt.DrawTextLayout(Vector2 { x: cx - icon / 2.0, y: cy - icon / 2.0 }, &gl, &t.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);

        // × close button, top-right inside the card.
        let ccx = card.right - 8.0 * s - close_d / 2.0;
        let ccy = card.top + 8.0 * s + close_d / 2.0;
        t.close_rect = RECT {
            left: (ccx - close_d / 2.0) as i32,
            top: (ccy - close_d / 2.0) as i32,
            right: (ccx + close_d / 2.0).ceil() as i32,
            bottom: (ccy + close_d / 2.0).ceil() as i32,
        };
        if t.close_hover {
            t.brush.SetColor(&color(1.0, 1.0, 1.0, 0.14));
            t.rt.FillEllipse(&D2D1_ELLIPSE { point: Vector2 { x: ccx, y: ccy }, radiusX: close_d / 2.0, radiusY: close_d / 2.0 }, &t.brush);
        }
        let arm = 4.25 * s;
        t.brush.SetColor(&color(1.0, 1.0, 1.0, if t.close_hover { 0.95 } else { 0.55 }));
        let _ = t.rt.DrawLine(Vector2 { x: ccx - arm, y: ccy - arm }, Vector2 { x: ccx + arm, y: ccy + arm }, &t.brush, 1.6 * s, None);
        let _ = t.rt.DrawLine(Vector2 { x: ccx - arm, y: ccy + arm }, Vector2 { x: ccx + arm, y: ccy - arm }, &t.brush, 1.6 * s, None);

        // Text.
        let simple = t.body.is_empty() && t.field.is_none();
        let ty = margin + pad + if simple { (icon - tm.height) / 2.0 } else { 0.0 };
        t.brush.SetColor(&color(1.0, 1.0, 1.0, 0.96));
        t.rt.DrawTextLayout(Vector2 { x: text_x, y: ty }, &tl, &t.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
        let mut y = ty + tm.height;
        if !t.body.is_empty() {
            y += 3.0 * s;
            t.brush.SetColor(&color(0.78, 0.79, 0.82, 1.0));
            t.rt.DrawTextLayout(Vector2 { x: text_x, y }, &bl, &t.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
            y += bm.height;
        }

        // Name field.
        if t.field.is_some() {
            let fr = D2D_RECT_F { left: text_x, top: y + field_gap, right: card.right - pad, bottom: y + field_gap + field_h };
            draw_field(t, fr)?;
        }
        t.rt.EndDraw(None, None)?;
    }
    Ok(())
}

unsafe fn draw_field(t: &mut Toast, fr: D2D_RECT_F) -> Result<()> {
    unsafe {
        let s = t.scale;
        let hovered = inside(&RECT { left: fr.left as i32, top: fr.top as i32, right: fr.right as i32, bottom: fr.bottom as i32 }, t.mouse);
        let (rt, brush, dwrite, fmt) = (t.rt.clone(), t.brush.clone(), t.dwrite.clone(), t.name_fmt.clone());
        let f = t.field.as_mut().unwrap();
        f.rect = RECT { left: fr.left as i32, top: fr.top as i32, right: fr.right.ceil() as i32, bottom: fr.bottom.ceil() as i32 };
        let rr = D2D1_ROUNDED_RECT { rect: fr, radiusX: 6.0 * s, radiusY: 6.0 * s };
        brush.SetColor(&color(1.0, 1.0, 1.0, if f.focused { 0.10 } else if hovered { 0.08 } else { 0.06 }));
        rt.FillRoundedRectangle(&rr, &brush);
        if f.focused {
            brush.SetColor(&color(0.40, 0.63, 1.0, 0.95));
            rt.DrawRoundedRectangle(&rr, &brush, 1.5 * s, None);
        } else {
            brush.SetColor(&color(1.0, 1.0, 1.0, if hovered { 0.30 } else { 0.18 }));
            rt.DrawRoundedRectangle(&rr, &brush, 1.0 * s, None);
        }

        let inner_l = fr.left + 9.0 * s;
        let inner_r = fr.right - 9.0 * s;
        let placeholder = f.text.is_empty() && !f.focused;
        let shown: String = if placeholder { "Name this recording".into() } else { f.value() };
        let wtext: Vec<u16> = shown.encode_utf16().collect();
        let layout = dwrite.CreateTextLayout(&wtext, &fmt, 10_000.0, fr.bottom - fr.top)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut m)?;

        // Caret x and horizontal scroll so the caret stays visible.
        let caret_x = if placeholder || f.caret == 0 {
            0.0
        } else {
            let (mut x, mut y) = (0f32, 0f32);
            let mut hm = DWRITE_HIT_TEST_METRICS::default();
            layout.HitTestTextPosition(f.utf16_pos(f.caret) - 1, true, &mut x, &mut y, &mut hm)?;
            x
        };
        let visible_w = inner_r - inner_l;
        if caret_x - f.scroll > visible_w {
            f.scroll = caret_x - visible_w;
        }
        if caret_x < f.scroll {
            f.scroll = caret_x;
        }
        if m.width < visible_w {
            f.scroll = 0.0;
        }
        let tx = inner_l - f.scroll;
        let ty = fr.top + (fr.bottom - fr.top - m.height) / 2.0;

        rt.PushAxisAlignedClip(&D2D_RECT_F { left: inner_l - 1.0, top: fr.top, right: inner_r + 1.0, bottom: fr.bottom }, D2D1_ANTIALIAS_MODE_ALIASED);
        if f.focused && f.all_selected && !f.text.is_empty() {
            brush.SetColor(&color(0.40, 0.63, 1.0, 0.45));
            rt.FillRectangle(&D2D_RECT_F { left: tx, top: ty, right: tx + m.width, bottom: ty + m.height }, &brush);
        }
        brush.SetColor(&if placeholder { color(1.0, 1.0, 1.0, 0.42) } else { color(1.0, 1.0, 1.0, 0.95) });
        rt.DrawTextLayout(Vector2 { x: tx, y: ty }, &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
        if f.focused && f.blink_on && !f.all_selected {
            let x = (tx + caret_x).round() + 0.5;
            brush.SetColor(&color(1.0, 1.0, 1.0, 0.95));
            let _ = rt.DrawLine(Vector2 { x, y: ty + 1.0 * s }, Vector2 { x, y: ty + m.height - 1.0 * s }, &brush, 1.2 * s, None);
        }
        rt.PopAxisAlignedClip();
        Ok(())
    }
}

/// Composite the rendered card at `alpha` (0..1).
fn present(t: &Toast, alpha: f32) {
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0) as u8,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let src = POINT { x: 0, y: 0 };
    unsafe {
        let _ = UpdateLayeredWindow(t.hwnd, None, Some(&t.pos), Some(&t.size), Some(t.memdc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
    }
}

fn redraw(t: &mut Toast) {
    if layout_and_render(t).is_ok() {
        let alpha = if t.phase == Phase::In { (t.phase_start.elapsed().as_secs_f32() * 1000.0 / FADE_IN_MS).min(1.0) } else { 1.0 };
        present(t, alpha);
    }
}

// ---------------------------------------------------------------------------------------------
// Animation + input
// ---------------------------------------------------------------------------------------------

fn tick() {
    let finished = TOAST.with(|cell| {
        let Ok(mut b) = cell.try_borrow_mut() else { return false };
        let Some(t) = b.as_mut() else { return false };
        // Caret blink.
        let mut blink_changed = false;
        if let Some(f) = t.field.as_mut() {
            if f.focused {
                let on = (f.blink_start.elapsed().as_millis() / BLINK_MS) % 2 == 0;
                if on != f.blink_on {
                    f.blink_on = on;
                    blink_changed = true;
                }
            }
        }
        let busy = t.hover || t.field.as_ref().is_some_and(|f| f.focused || f.dirty());
        let ms = t.phase_start.elapsed().as_secs_f32() * 1000.0;
        match t.phase {
            Phase::In => {
                let a = ms / FADE_IN_MS;
                present(t, a);
                if a >= 1.0 {
                    t.phase = Phase::Hold;
                    t.phase_start = Instant::now();
                }
            }
            Phase::Hold => {
                if busy {
                    t.phase_start = Instant::now(); // hovering / typing keeps it open
                } else if ms >= t.hold_ms {
                    t.phase = Phase::Out;
                    t.phase_start = Instant::now();
                }
            }
            Phase::Out => {
                if busy {
                    t.phase = Phase::Hold;
                    t.phase_start = Instant::now();
                    present(t, 1.0);
                } else {
                    let a = 1.0 - ms / FADE_OUT_MS;
                    present(t, a);
                    if a <= 0.0 {
                        return true;
                    }
                }
            }
        }
        if blink_changed {
            redraw(t);
        }
        false
    });
    if finished {
        close(false);
    }
}

fn read_clipboard(hwnd: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let mut out = None;
        if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if !p.is_null() {
                let mut len = 0;
                while *p.add(len) != 0 && len < 4096 {
                    len += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)));
                let _ = GlobalUnlock(g);
            }
        }
        let _ = CloseClipboard();
        out
    }
}

enum After {
    Nothing,
    Close { open: bool },
}

/// Click inside the name field: focus it (first click selects all) or move the caret.
fn field_click(hwnd: HWND, x: i32) {
    let activate = TOAST.with(|c| {
        let Ok(mut b) = c.try_borrow_mut() else { return false };
        let Some(t) = b.as_mut() else { return false };
        let Some(f) = t.field.as_mut() else { return false };
        let first = !f.focused;
        if first {
            f.focused = true;
            f.all_selected = true;
            f.caret = f.text.len();
        } else {
            // Caret to the clicked character.
            f.all_selected = false;
            let wtext: Vec<u16> = f.value().encode_utf16().collect();
            if let Ok(layout) = unsafe { t.dwrite.CreateTextLayout(&wtext, &t.name_fmt, 10_000.0, 100.0) } {
                let rel = x as f32 - (f.rect.left as f32 + 9.0 * t.scale) + f.scroll;
                let (mut trailing, mut inside_) = (BOOL(0), BOOL(0));
                let mut hm = DWRITE_HIT_TEST_METRICS::default();
                if unsafe { layout.HitTestPoint(rel, 5.0, &mut trailing, &mut inside_, &mut hm) }.is_ok() {
                    f.caret = f.char_pos(hm.textPosition + trailing.0 as u32).min(f.text.len());
                }
            }
        }
        f.blink_start = Instant::now();
        f.blink_on = true;
        redraw(t);
        first
    });
    if activate {
        unsafe {
            set_activatable(hwnd, true);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
    }
}

fn edit_char(hwnd: HWND, unit: u16) -> After {
    TOAST.with(|c| {
        let Ok(mut b) = c.try_borrow_mut() else { return After::Nothing };
        let Some(t) = b.as_mut() else { return After::Nothing };
        let Some(f) = t.field.as_mut().filter(|f| f.focused) else { return After::Nothing };
        match unit {
            0x0D => return After::Close { open: false },              // Enter
            0x1B => {
                f.text = f.original.chars().collect();                // Esc: revert
                return After::Close { open: false };
            }
            0x01 => f.all_selected = true,                            // Ctrl+A
            0x08 => {
                if f.all_selected {
                    f.text.clear();
                    f.caret = 0;
                    f.all_selected = false;
                } else if f.caret > 0 {
                    f.caret -= 1;
                    f.text.remove(f.caret);
                }
            }
            0x16 => {
                if let Some(s) = read_clipboard(hwnd) {                // Ctrl+V
                    f.insert(&s.replace(['\r', '\n'], " "));
                }
            }
            u if (0xD800..0xDC00).contains(&u) => f.pending_high = Some(u),
            u if (0xDC00..0xE000).contains(&u) => {
                if let Some(hi) = f.pending_high.take() {
                    let s = String::from_utf16_lossy(&[hi, u]);
                    f.insert(&s);
                }
            }
            u if u >= 0x20 => {
                if let Some(ch) = char::from_u32(u as u32) {
                    f.insert(&ch.to_string());
                }
            }
            _ => {}
        }
        f.blink_start = Instant::now();
        f.blink_on = true;
        redraw(t);
        After::Nothing
    })
}

fn edit_key(vk: u16) {
    TOAST.with(|c| {
        let Ok(mut b) = c.try_borrow_mut() else { return };
        let Some(t) = b.as_mut() else { return };
        let Some(f) = t.field.as_mut().filter(|f| f.focused) else { return };
        let len = f.text.len();
        let handled = match vk {
            0x25 => { f.caret = if f.all_selected { 0 } else { f.caret.saturating_sub(1) }; true } // Left
            0x27 => { f.caret = if f.all_selected { len } else { (f.caret + 1).min(len) }; true } // Right
            0x24 => { f.caret = 0; true }   // Home
            0x23 => { f.caret = len; true } // End
            0x2E => {
                // Delete
                if f.all_selected {
                    f.text.clear();
                    f.caret = 0;
                } else if f.caret < len {
                    f.text.remove(f.caret);
                }
                true
            }
            _ => false,
        };
        if handled {
            f.all_selected = false;
            f.blink_start = Instant::now();
            f.blink_on = true;
            redraw(t);
        }
    });
}

fn hit(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            // Only the name field may take focus.
            let on_field = TOAST.with(|c| {
                c.try_borrow().ok().is_some_and(|b| b.as_ref().is_some_and(|t| t.field.as_ref().is_some_and(|f| inside(&f.rect, t.mouse))))
            });
            LRESULT(if on_field { MA_ACTIVATE } else { MA_NOACTIVATE } as isize)
        }
        WM_TIMER => {
            tick();
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let cursor = TOAST.with(|c| {
                let b = c.try_borrow().ok()?;
                let t = b.as_ref()?;
                Some(if t.field.as_ref().is_some_and(|f| inside(&f.rect, t.mouse)) {
                    IDC_IBEAM
                } else if t.close_hover || t.open.is_some() {
                    IDC_HAND
                } else {
                    IDC_ARROW
                })
            });
            unsafe {
                if let Ok(c) = LoadCursorW(None, cursor.unwrap_or(IDC_ARROW)) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            TOAST.with(|c| {
                let Ok(mut b) = c.try_borrow_mut() else { return };
                let Some(t) = b.as_mut() else { return };
                let entering = msg == WM_MOUSEMOVE;
                if entering && !t.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    t.tracking = true;
                }
                if !entering {
                    t.tracking = false;
                }
                let prev = (t.hover, t.close_hover, t.mouse);
                t.mouse = if entering { hit(lp) } else { (-1, -1) };
                t.hover = entering;
                t.close_hover = entering && inside(&t.close_rect, t.mouse);
                let field_changed = t.field.as_ref().is_some_and(|f| inside(&f.rect, prev.2) != inside(&f.rect, t.mouse));
                if prev.0 != t.hover || prev.1 != t.close_hover || field_changed {
                    redraw(t);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let p = hit(lp);
            let on_field = TOAST.with(|c| {
                c.try_borrow_mut().ok().is_some_and(|mut b| {
                    b.as_mut().is_some_and(|t| {
                        t.mouse = p;
                        t.field.as_ref().is_some_and(|f| inside(&f.rect, p))
                    })
                })
            });
            if on_field {
                field_click(hwnd, p.0);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let p = hit(lp);
            let what = TOAST.with(|c| {
                let b = c.try_borrow().ok()?;
                let t = b.as_ref()?;
                if t.field.as_ref().is_some_and(|f| inside(&f.rect, p)) {
                    None // clicks in the field edit; they never close
                } else {
                    Some(!inside(&t.close_rect, p)) // × closes; the card opens
                }
            });
            if let Some(open) = what {
                close(open);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            close(false);
            LRESULT(0)
        }
        WM_CHAR => {
            if let After::Close { open } = edit_char(hwnd, wp.0 as u16) {
                close(open);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            edit_key(wp.0 as u16);
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // Clicked somewhere else while editing: that closes (and saves) the toast.
            if (wp.0 & 0xFFFF) == 0 {
                let editing = TOAST.with(|c| c.try_borrow().ok().is_some_and(|b| b.as_ref().is_some_and(|t| t.visible && t.field.as_ref().is_some_and(|f| f.focused))));
                if editing {
                    close(false);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Test hook: the toast window and the centre of its name field (window coordinates).
#[doc(hidden)]
pub fn debug_field_center() -> Option<(HWND, i32, i32)> {
    TOAST.with(|c| {
        let b = c.try_borrow().ok()?;
        let t = b.as_ref()?;
        let r = t.field.as_ref()?.rect;
        Some((t.hwnd, (r.left + r.right) / 2, (r.top + r.bottom) / 2))
    })
}

// ---------------------------------------------------------------------------------------------
// Preview (the real toast is excluded from screen capture, so it cannot be screenshotted)
// ---------------------------------------------------------------------------------------------

pub struct PreviewName<'a> {
    pub text: &'a str,
    pub focused: bool,
    pub all_selected: bool,
}

/// Render a toast (without showing it) onto a grey backdrop and save it as PNG.
pub fn preview_png(kind: Kind, title: &str, body: &str, clickable: bool, close_hover: bool, name: Option<PreviewName>, path: &std::path::Path) -> Result<()> {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let mut t = create()?;
    t.kind = kind;
    t.title = title.into();
    t.body = body.into();
    t.open = clickable.then(PathBuf::new);
    t.close_hover = close_hover;
    t.field = name.map(|n| NameField {
        text: n.text.chars().collect(),
        original: n.text.into(),
        caret: n.text.chars().count(),
        all_selected: n.all_selected,
        focused: n.focused,
        rect: RECT::default(),
        scroll: 0.0,
        blink_start: Instant::now(),
        blink_on: true,
        commit: None,
        pending_high: None,
    });
    layout_and_render(&mut t)?;
    let (w, h) = (t.size.cx as usize, t.size.cy as usize);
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
        GetDIBits(t.memdc, t.bitmap.unwrap(), 0, h as u32, Some(bgra.as_mut_ptr().cast()), &bmi as *const _ as *mut _, DIB_RGB_COLORS);
        let _ = DestroyWindow(t.hwnd);
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    fn field(s: &str) -> NameField {
        NameField {
            text: s.chars().collect(), original: s.into(), caret: s.chars().count(), all_selected: true, focused: true,
            rect: RECT::default(), scroll: 0.0, blink_start: Instant::now(), blink_on: true, commit: None, pending_high: None,
        }
    }
    #[test]
    fn editing() {
        let mut f = field("2026-12-15_18-57-16");
        assert!(!f.dirty());
        f.insert("Boss fight: take 2?"); // replaces the selection; drops : and ?
        assert_eq!(f.value(), "Boss fight take 2");
        assert!(f.dirty());
        assert_eq!(f.utf16_pos(f.caret), 17);
        let mut g = field("a😀b");
        assert_eq!(g.utf16_pos(2), 3); // emoji is 2 UTF-16 units
        assert_eq!(g.char_pos(3), 2);
        g.all_selected = false;
        g.caret = 3;
        g.insert("c");
        assert_eq!(g.value(), "a😀bc");
    }
}
