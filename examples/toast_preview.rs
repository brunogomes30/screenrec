//! Renders the tray toasts and the Stop pill to PNGs: cargo run --release --example toast_preview -- <out-dir>
use screenrec::toast::{preview_png, Kind, PreviewName};

fn main() -> anyhow::Result<()> {
    let arg = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    if arg == "--live" {
        return live();
    }
    if arg == "--live-rename" {
        return live_rename(std::path::PathBuf::from(std::env::args().nth(2).expect("dir")));
    }
    let out = std::path::PathBuf::from(arg);
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let stats = "00:01:23  ·  2140 frames  ·  1203 inputs";
    let name = |text, focused, all_selected| Some(PreviewName { text, focused, all_selected });
    preview_png(Kind::Saved, "Recording saved", stats, true, false, name("2026-12-15_18-57-16", false, true), &out.join("toast-saved.png"))?;
    preview_png(Kind::Saved, "Recording saved", stats, true, false, name("2026-12-15_18-57-16", true, true), &out.join("toast-saved-selected.png"))?;
    preview_png(Kind::Saved, "Recording saved", stats, true, false, name("Boss fight take 2", true, false), &out.join("toast-saved-typing.png"))?;
    preview_png(Kind::Saved, "Recording saved", stats, true, true, name("2026-12-15_18-57-16", false, true), &out.join("toast-saved-close-hover.png"))?;
    preview_png(Kind::Recording, "Recording started", "Lenovo DisplayHDR (2880x1800) at 30 fps. Click the tray icon to stop.", false, false, None, &out.join("toast-started.png"))?;
    let (_, monitors) = screenrec::displays::enumerate()?;
    let primary = screenrec::displays::pick(&monitors, Some("primary"))?;
    screenrec::stopbutton::preview_png(&primary, 83, &out.join("stop-pill.png"))?;
    preview_png(Kind::Error, "Could not start recording", "already recording (pid 1234, C:\\Users\\you\\Videos\\screenrec\\2026-12-15_18-57-16)", false, false, None, &out.join("toast-error.png"))?;
    Ok(())
}

/// Show the real toast for ~6 s (pumping messages) to check it end to end.
fn live() -> anyhow::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    screenrec::toast::show(Kind::Saved, "Recording saved", "Preview of screenrec's toast (this is a test)", None);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(6);
    let mut msg = MSG::default();
    while std::time::Instant::now() < end {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

fn pump(ms: u64) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    let mut msg = MSG::default();
    while std::time::Instant::now() < end {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// End-to-end check of the name field: click it, type, press Enter, expect the commit callback.
fn live_rename(dir: std::path::PathBuf) -> anyhow::Result<()> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let name = dir.file_name().unwrap().to_string_lossy().to_string();
    let target = dir.clone();
    screenrec::toast::show_with_name(Kind::Saved, "Recording saved", "rename test", Some(dir.clone()), &name, Box::new(move |new| {
        let to = target.parent().unwrap().join(&new);
        println!("commit: {new:?} -> rename {}", std::fs::rename(&target, &to).map(|_| "ok".to_string()).unwrap_or_else(|e| e.to_string()));
        Some(to)
    }));
    pump(400);
    let (hwnd, x, y) = screenrec::toast::debug_field_center().expect("field");
    let lp = LPARAM(((y as isize) << 16) | (x as isize & 0xFFFF));
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), lp);
        let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(1), lp);
    }
    pump(150);
    for ch in "Take 2".encode_utf16() {
        unsafe { let _ = PostMessageW(Some(hwnd), WM_CHAR, WPARAM(ch as usize), LPARAM(0)); }
    }
    pump(400);
    unsafe { let _ = PostMessageW(Some(hwnd), WM_CHAR, WPARAM(0x0D), LPARAM(0)); } // Enter closes + commits
    pump(300);
    println!("visible after Enter: {}", unsafe { IsWindowVisible(hwnd).as_bool() });
    Ok(())
}
