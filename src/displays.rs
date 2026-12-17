//! GPUs and monitors via DXGI (physical pixels; the process is per-monitor DPI aware).

use crate::util::{from_wide, wide};
use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, DISPLAY_DEVICEW,
    ENUM_CURRENT_SETTINGS, HMONITOR, MONITORINFO,
};

#[derive(Serialize, Clone, Debug)]
pub struct Adapter {
    pub index: u32,
    pub name: String,
    pub vendor: String,
    pub luid: String,
    pub dedicated_vram_mb: u64,
    pub software: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct Monitor {
    pub index: usize,
    pub name: String,
    pub device: String,
    pub adapter_index: u32,
    pub adapter: String,
    pub vendor: String,
    pub luid: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub refresh_hz: u32,
    pub primary: bool,
    #[serde(skip)]
    pub hmonitor: isize,
}

impl Monitor {
    pub fn hmonitor(&self) -> HMONITOR {
        HMONITOR(self.hmonitor as *mut _)
    }
}

fn vendor_name(id: u32) -> String {
    match id {
        0x10DE => "nvidia".into(),
        0x1002 | 0x1022 => "amd".into(),
        0x8086 => "intel".into(),
        0x1414 => "microsoft".into(),
        other => format!("0x{other:04x}"),
    }
}

/// Same spelling Windows uses inside performance-counter instance names (lower-cased).
pub fn luid_key(high: i32, low: u32) -> String {
    format!("0x{:08x}_0x{:08x}", high as u32, low)
}

pub fn enumerate() -> Result<(Vec<Adapter>, Vec<Monitor>)> {
    let mut adapters = Vec::new();
    let mut monitors = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut ai = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let d = adapter.GetDesc1()?;
            let a = Adapter {
                index: ai,
                name: from_wide(&d.Description),
                vendor: vendor_name(d.VendorId),
                luid: luid_key(d.AdapterLuid.HighPart, d.AdapterLuid.LowPart),
                dedicated_vram_mb: (d.DedicatedVideoMemory / (1 << 20)) as u64,
                software: d.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
            };
            let mut oi = 0u32;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                oi += 1;
                let od = output.GetDesc()?;
                if !od.AttachedToDesktop.as_bool() {
                    continue;
                }
                let device = from_wide(&od.DeviceName);
                let r = od.DesktopCoordinates;
                monitors.push(Monitor {
                    index: monitors.len(),
                    name: friendly_name(&device),
                    refresh_hz: refresh_rate(&device),
                    primary: is_primary(od.Monitor),
                    device,
                    adapter_index: ai,
                    adapter: a.name.clone(),
                    vendor: a.vendor.clone(),
                    luid: a.luid.clone(),
                    x: r.left,
                    y: r.top,
                    width: r.right - r.left,
                    height: r.bottom - r.top,
                    hmonitor: od.Monitor.0 as isize,
                });
            }
            adapters.push(a);
            ai += 1;
        }
    }
    Ok((adapters, monitors))
}

fn friendly_name(device: &str) -> String {
    unsafe {
        let mut dd = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        let w = wide(device);
        if EnumDisplayDevicesW(PCWSTR(w.as_ptr()), 0, &mut dd, 0).as_bool() {
            return from_wide(&dd.DeviceString);
        }
    }
    device.to_string()
}

fn refresh_rate(device: &str) -> u32 {
    unsafe {
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let w = wide(device);
        if EnumDisplaySettingsW(PCWSTR(w.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
            return dm.dmDisplayFrequency;
        }
    }
    0
}

fn is_primary(h: HMONITOR) -> bool {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(h, &mut mi).as_bool() && (mi.dwFlags & 1) != 0
    }
}

/// `None`/"primary" -> primary monitor, "1" -> index, "DISPLAY2" or "\\.\DISPLAY2" -> by device.
pub fn pick(monitors: &[Monitor], selector: Option<&str>) -> Result<Monitor> {
    if monitors.is_empty() {
        bail!("no monitors attached to the desktop were found");
    }
    match selector {
        None | Some("") | Some("primary") => {
            Ok(monitors.iter().find(|m| m.primary).unwrap_or(&monitors[0]).clone())
        }
        Some(s) if s.chars().all(|c| c.is_ascii_digit()) => {
            let i: usize = s.parse()?;
            monitors
                .get(i)
                .cloned()
                .ok_or_else(|| anyhow!("monitor index {i} out of range (0..{})", monitors.len() - 1))
        }
        Some(s) => {
            let want = s.trim_start_matches(['\\', '.']).to_ascii_uppercase();
            monitors
                .iter()
                .find(|m| m.device.to_ascii_uppercase().ends_with(&want))
                .cloned()
                .ok_or_else(|| anyhow!("no monitor matches {s:?}; run `screenrec monitors`"))
        }
    }
}
