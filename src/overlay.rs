//! Input overlay burned into the video (never shown on the real screen).
//!
//! The input thread sends key / mouse-button / wheel / gamepad-button presses (not mouse motion)
//! over a bounded channel; the video thread folds them into "chips" (`Ctrl + Shift + S`,
//! `LMB ×2`, `Pad A`) stacked bottom-left plus a ripple at each click, and draws them with
//! Direct2D straight onto the GPU texture that goes to the encoder. Nothing is drawn (zero cost)
//! when there is nothing to show.

use anyhow::Result;
use std::collections::{HashMap, VecDeque};
use windows::core::{w, Interface};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows_numerics::Vector2;

pub enum OvKind {
    Key { vk: u16, name: String, down: bool },
    Mouse { button: &'static str, down: bool, x: i32, y: i32 },
    Wheel { delta: i16, horizontal: bool },
    Pad { pad: u32, button: &'static str, down: bool },
}

pub struct OvEvent {
    pub t: i64,
    pub kind: OvKind,
}

pub type OverlaySender = crossbeam_channel::Sender<OvEvent>;
pub type OverlayReceiver = crossbeam_channel::Receiver<OvEvent>;

pub fn channel() -> (OverlaySender, OverlayReceiver) {
    crossbeam_channel::bounded(8192) // cosmetic only: the input thread uses try_send, never blocks
}

const CHIP_LINGER_NS: i64 = 2_000_000_000; // visible after release
const CHIP_FADE_NS: i64 = 400_000_000;
const REPEAT_WINDOW_NS: i64 = 1_500_000_000; // same press again within this => "×N"
const RIPPLE_NS: i64 = 600_000_000;
const MAX_CHIPS: usize = 6;

fn modifier(vk: u16) -> Option<(u8, &'static str)> {
    match vk {
        0xA2 | 0xA3 | 0x11 => Some((0, "Ctrl")),
        0xA0 | 0xA1 | 0x10 => Some((1, "Shift")),
        0xA4 | 0xA5 | 0x12 => Some((2, "Alt")),
        0x5B | 0x5C => Some((3, "Win")),
        _ => None,
    }
}

fn display_key(name: &str) -> String {
    match name {
        "Left" => "←".into(),
        "Right" => "→".into(),
        "Up" => "↑".into(),
        "Down" => "↓".into(),
        "Backspace" => "⌫ Backspace".into(),
        "Enter" | "NumEnter" => "⏎ Enter".into(),
        "Space" => "␣ Space".into(),
        other => other.to_string(),
    }
}

fn mouse_label(button: &str) -> &'static str {
    match button {
        "left" => "LMB",
        "right" => "RMB",
        "middle" => "MMB",
        "x1" => "Mouse 4",
        "x2" => "Mouse 5",
        _ => "Mouse",
    }
}

struct Chip {
    id: u64,
    label: String,
    count: u32,
    held: u32, // number of inputs currently holding it down
    modifier_only: bool,
    last: i64,
}

struct Ripple {
    x: f32,
    y: f32,
    t: i64,
    color: [f32; 3],
}

/// Folds press/release events into what should be on screen.
pub struct OverlayState {
    chips: VecDeque<Chip>,
    ripples: Vec<Ripple>,
    mods: [bool; 4],
    holders: HashMap<String, u64>, // input identity -> chip id holding it
    next_id: u64,
    origin: (i32, i32),
    size: (f32, f32),
}

impl OverlayState {
    /// `origin` = top-left of the captured monitor in virtual-desktop pixels.
    pub fn new(origin: (i32, i32), size: (u32, u32)) -> Self {
        Self {
            chips: VecDeque::new(),
            ripples: vec![],
            mods: [false; 4],
            holders: HashMap::new(),
            next_id: 1,
            origin,
            size: (size.0 as f32, size.1 as f32),
        }
    }

    fn mods_prefix(&self) -> String {
        let names = ["Ctrl", "Shift", "Alt", "Win"];
        let mut s = String::new();
        for (i, on) in self.mods.iter().enumerate() {
            if *on {
                s.push_str(names[i]);
                s.push_str(" + ");
            }
        }
        s
    }

    /// A non-modifier press (key, mouse button, wheel, pad button).
    fn press(&mut self, ident: String, label: String, t: i64, hold: bool) {
        // Turn a lone "Ctrl" chip that is still held into "Ctrl + S".
        if let Some(last) = self.chips.back_mut() {
            if last.modifier_only && last.held > 0 && label.starts_with(&last.label) {
                last.label = label;
                last.modifier_only = false;
                last.last = t;
                if hold {
                    last.held += 1;
                    self.holders.insert(ident, last.id);
                }
                return;
            }
            if !last.modifier_only && last.label == label && t - last.last < REPEAT_WINDOW_NS {
                last.count += 1;
                last.last = t;
                if hold {
                    last.held += 1;
                    self.holders.insert(ident, last.id);
                }
                return;
            }
        }
        let id = self.push(label, false, t, hold);
        if hold {
            self.holders.insert(ident, id);
        }
    }

    fn push(&mut self, label: String, modifier_only: bool, t: i64, hold: bool) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.chips.push_back(Chip { id, label, count: 1, held: hold as u32, modifier_only, last: t });
        while self.chips.len() > MAX_CHIPS {
            self.chips.pop_front();
        }
        id
    }

    fn release(&mut self, ident: &str, t: i64) {
        if let Some(id) = self.holders.remove(ident) {
            if let Some(c) = self.chips.iter_mut().find(|c| c.id == id) {
                c.held = c.held.saturating_sub(1);
                c.last = t;
            }
        }
    }

    pub fn apply(&mut self, ev: OvEvent) {
        let t = ev.t;
        match ev.kind {
            OvKind::Key { vk, name, down } => {
                let ident = format!("k{vk}");
                if let Some((slot, _)) = modifier(vk) {
                    if down {
                        if self.mods[slot as usize] {
                            return;
                        }
                        self.mods[slot as usize] = true;
                        let label = self.mods_prefix().trim_end_matches(" + ").to_string();
                        // Ctrl then Shift while still holding: grow the same chip.
                        let grow = self.chips.back().is_some_and(|c| c.modifier_only && c.held > 0);
                        if grow {
                            let last = self.chips.back_mut().unwrap();
                            last.label = label;
                            last.held += 1;
                            last.last = t;
                            let id = last.id;
                            self.holders.insert(ident, id);
                        } else {
                            let id = self.push(label, true, t, true);
                            self.holders.insert(ident, id);
                        }
                    } else {
                        self.mods[slot as usize] = false;
                        self.release(&ident, t);
                    }
                } else if down {
                    let label = format!("{}{}", self.mods_prefix(), display_key(&name));
                    self.press(ident, label, t, true);
                } else {
                    self.release(&ident, t);
                }
            }
            OvKind::Mouse { button, down, x, y } => {
                let ident = format!("m{button}");
                if down {
                    let label = format!("{}{}", self.mods_prefix(), mouse_label(button));
                    self.press(ident, label, t, true);
                    let (vx, vy) = ((x - self.origin.0) as f32, (y - self.origin.1) as f32);
                    if vx >= 0.0 && vy >= 0.0 && vx < self.size.0 && vy < self.size.1 {
                        let color = match button {
                            "left" => [1.0, 0.78, 0.16],
                            "right" => [0.27, 0.67, 1.0],
                            "middle" => [0.35, 0.86, 0.47],
                            _ => [0.78, 0.47, 1.0],
                        };
                        self.ripples.push(Ripple { x: vx, y: vy, t, color });
                    }
                } else {
                    self.release(&ident, t);
                }
            }
            OvKind::Wheel { delta, horizontal } => {
                let arrow = match (horizontal, delta > 0) {
                    (false, true) => "Scroll ▲",
                    (false, false) => "Scroll ▼",
                    (true, true) => "Scroll ▶",
                    (true, false) => "Scroll ◀",
                };
                let label = format!("{}{arrow}", self.mods_prefix());
                self.press(String::new(), label, t, false);
            }
            OvKind::Pad { pad, button, down } => {
                let ident = format!("p{pad}{button}");
                if down {
                    let label = if pad == 0 { format!("Pad {button}") } else { format!("Pad{} {button}", pad + 1) };
                    self.press(ident, label, t, true);
                } else {
                    self.release(&ident, t);
                }
            }
        }
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        self.size = (w as f32, h as f32);
    }

    /// Drop expired chips/ripples; returns whether anything is left to draw.
    pub fn prune(&mut self, now: i64) -> bool {
        self.chips.retain(|c| c.held > 0 || now - c.last < CHIP_LINGER_NS);
        self.ripples.retain(|r| now - r.t < RIPPLE_NS);
        !self.chips.is_empty() || !self.ripples.is_empty()
    }
}

// ---------------------------------------------------------------------------------------------
// Direct2D renderer
// ---------------------------------------------------------------------------------------------

fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

pub struct OverlayRenderer {
    ctx: ID2D1DeviceContext,
    dwrite: IDWriteFactory,
    format: IDWriteTextFormat,
    brush: ID2D1SolidColorBrush,
    targets: HashMap<usize, ID2D1Bitmap1>,
    scale: f32,
}

impl OverlayRenderer {
    pub fn new(device: &ID3D11Device, video_height: u32) -> Result<Self> {
        unsafe {
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let d2d_device = factory.CreateDevice(&dxgi)?;
            let ctx = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let scale = (video_height as f32 / 1080.0).max(0.5);
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = dwrite.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                26.0 * scale,
                w!("en-us"),
            )?;
            let brush = ctx.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)?;
            Ok(Self { ctx, dwrite, format, brush, targets: HashMap::new(), scale })
        }
    }

    fn target(&mut self, tex: &ID3D11Texture2D) -> Result<ID2D1Bitmap1> {
        let key = tex.as_raw() as usize;
        if let Some(b) = self.targets.get(&key) {
            return Ok(b.clone());
        }
        if self.targets.len() > 64 {
            self.targets.clear();
        }
        let surface: IDXGISurface = tex.cast()?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let bmp = unsafe { self.ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))? };
        self.targets.insert(key, bmp.clone());
        Ok(bmp)
    }

    /// Draw the overlay onto `tex` (the encoder's input surface for this frame).
    pub fn draw(&mut self, tex: &ID3D11Texture2D, state: &OverlayState, now: i64) -> Result<()> {
        let target = self.target(tex)?;
        let s = self.scale;
        let (_, h) = state.size;
        unsafe {
            self.ctx.SetTarget(&target);
            self.ctx.BeginDraw();

            // Click ripples.
            for r in &state.ripples {
                let p = ((now - r.t) as f32 / RIPPLE_NS as f32).clamp(0.0, 1.0);
                let radius = (10.0 + 34.0 * p) * s;
                let a = 1.0 - p;
                self.brush.SetColor(&color(r.color[0], r.color[1], r.color[2], 0.35 * a));
                let e = D2D1_ELLIPSE { point: Vector2 { x: r.x, y: r.y }, radiusX: radius, radiusY: radius };
                self.ctx.FillEllipse(&e, &self.brush);
                self.brush.SetColor(&color(r.color[0], r.color[1], r.color[2], 0.95 * a));
                self.ctx.DrawEllipse(&e, &self.brush, 3.0 * s, None);
            }

            // Chips, newest at the bottom.
            let pad_x = 16.0 * s;
            let chip_h = 46.0 * s;
            let gap = 8.0 * s;
            let mut y = h - 28.0 * s - chip_h;
            for chip in state.chips.iter().rev() {
                let alpha = if chip.held > 0 {
                    1.0
                } else {
                    let left = CHIP_LINGER_NS - (now - chip.last);
                    (left as f32 / CHIP_FADE_NS as f32).clamp(0.0, 1.0)
                };
                let text = if chip.count > 1 { format!("{}  ×{}", chip.label, chip.count) } else { chip.label.clone() };
                let wtext: Vec<u16> = text.encode_utf16().collect();
                let layout = self.dwrite.CreateTextLayout(&wtext, &self.format, 4000.0, chip_h)?;
                let mut m = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut m)?;
                let x = 28.0 * s;
                let rect = D2D_RECT_F { left: x, top: y, right: x + m.width + 2.0 * pad_x, bottom: y + chip_h };
                let rr = D2D1_ROUNDED_RECT { rect, radiusX: 10.0 * s, radiusY: 10.0 * s };
                let (bg, fg) = if chip.held > 0 {
                    (color(0.98, 0.98, 0.98, 0.94 * alpha), color(0.08, 0.08, 0.08, alpha))
                } else {
                    (color(0.07, 0.07, 0.08, 0.80 * alpha), color(1.0, 1.0, 1.0, alpha))
                };
                self.brush.SetColor(&bg);
                self.ctx.FillRoundedRectangle(&rr, &self.brush);
                self.brush.SetColor(&color(1.0, 1.0, 1.0, 0.25 * alpha));
                self.ctx.DrawRoundedRectangle(&rr, &self.brush, 1.5 * s, None);
                self.brush.SetColor(&fg);
                let ty = y + (chip_h - m.height) / 2.0;
                self.ctx.DrawTextLayout(Vector2 { x: x + pad_x, y: ty }, &layout, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
                y -= chip_h + gap;
            }

            self.ctx.EndDraw(None, None)?;
            self.ctx.SetTarget(None);
        }
        Ok(())
    }
}

/// XInput button bits -> names, in display order.
pub const PAD_BUTTONS: [(u16, &str); 14] = [
    (0x1000, "A"), (0x2000, "B"), (0x4000, "X"), (0x8000, "Y"),
    (0x0100, "LB"), (0x0200, "RB"), (0x0010, "Start"), (0x0020, "Back"),
    (0x0040, "LS"), (0x0080, "RS"),
    (0x0001, "D-Pad ↑"), (0x0002, "D-Pad ↓"), (0x0004, "D-Pad ←"), (0x0008, "D-Pad →"),
];

#[cfg(test)]
mod tests {
    use super::*;
    fn key(t: i64, vk: u16, name: &str, down: bool) -> OvEvent {
        OvEvent { t, kind: OvKind::Key { vk, name: name.into(), down } }
    }
    #[test]
    fn combos_and_repeats() {
        let mut s = OverlayState::new((0, 0), (1920, 1080));
        s.apply(key(0, 0xA2, "LCtrl", true));
        s.apply(key(1, 0xA0, "LShift", true));
        s.apply(key(2, 0x53, "S", true));
        assert_eq!(s.chips.len(), 1);
        assert_eq!(s.chips[0].label, "Ctrl + Shift + S");
        s.apply(key(3, 0x53, "S", false));
        s.apply(key(4, 0xA0, "LShift", false));
        s.apply(key(5, 0xA2, "LCtrl", false));
        s.apply(key(10, 0x57, "W", true));
        s.apply(key(11, 0x57, "W", false));
        s.apply(key(12, 0x57, "W", true));
        assert_eq!(s.chips.back().unwrap().label, "W");
        assert_eq!(s.chips.back().unwrap().count, 2);
        assert!(s.prune(13));
        assert!(!s.prune(12 + CHIP_LINGER_NS + 1 + 10_000_000_000) || s.chips.back().unwrap().held > 0);
    }
    #[test]
    fn click_ripple_inside_monitor_only() {
        let mut s = OverlayState::new((1920, 0), (1920, 1080));
        s.apply(OvEvent { t: 0, kind: OvKind::Mouse { button: "left", down: true, x: 100, y: 100 } });
        assert!(s.ripples.is_empty()); // click on another monitor
        s.apply(OvEvent { t: 0, kind: OvKind::Mouse { button: "left", down: true, x: 2000, y: 100 } });
        assert_eq!(s.ripples.len(), 1);
        assert_eq!(s.chips.back().unwrap().label, "LMB");
    }
}
