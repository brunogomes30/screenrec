//! Notification-area (system tray) icon.
//!
//! Left-click the icon to start / stop recording. Right-click for the menu: Start / Stop plus
//! quick settings (monitor,
//! frame rate, quality, codec, cursor), open the recordings folder or the last video, and
//! "Start with Windows". The icon turns red while recording and its tooltip shows elapsed time,
//! fps and input count. It drives the same background recorder as `screenrec start/stop`, so a
//! recording started by an agent shows up here too (and can be stopped from here).

use crate::control;
use crate::displays;
use crate::session::RecordOpts;
use crate::util::{read_json, wide, write_json_atomic};
use crate::video::Codec;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use crate::toast::{self, Kind};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_JOB_DONE: u32 = WM_APP + 2;
const TIMER_ID: usize = 1;

const ID_TOGGLE: usize = 1;
const ID_OPEN_ROOT: usize = 2;
const ID_OPEN_LAST: usize = 3;
const ID_STARTUP: usize = 4;
const ID_EXIT: usize = 5;
const ID_CURSOR: usize = 6;
const ID_OVERLAY: usize = 7;
const ID_STOP_BUTTON: usize = 8;
const ID_BORDER: usize = 9;
const ID_MON: usize = 100; // 100 = primary, 101 + i = monitor i
const ID_FPS: usize = 200;
const ID_QUALITY: usize = 300;
const ID_CODEC: usize = 400;

const FPS: [u32; 5] = [15, 24, 30, 60, 120];
const QUALITY: [(&str, u32); 4] = [("Low", 40), ("Medium", 55), ("High", 70), ("Very high", 85)];
const CODECS: [(&str, Codec); 2] = [("H.264 (crash-safe file)", Codec::H264), ("HEVC (smaller files)", Codec::Hevc)];

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("screenrec");

#[derive(Serialize, Deserialize, Clone, Debug)]
struct TraySettings {
    monitor: String,
    fps: u32,
    quality: u32,
    codec: Codec,
    cursor: bool,
    #[serde(default = "yes")]
    overlay: bool,
    #[serde(default = "yes")]
    stop_button: bool,
    #[serde(default = "yes")]
    border: bool,
}

fn yes() -> bool {
    true
}

impl Default for TraySettings {
    fn default() -> Self {
        Self { monitor: "primary".into(), fps: 30, quality: 70, codec: Codec::H264, cursor: true, overlay: true, stop_button: true, border: true }
    }
}

impl TraySettings {
    fn opts(&self) -> RecordOpts {
        RecordOpts {
            fps: self.fps,
            quality: self.quality,
            codec: self.codec,
            monitor: self.monitor.clone(),
            no_cursor: !self.cursor,
            no_input_overlay: !self.overlay,
            no_stop_button: !self.stop_button,
            no_border: !self.border,
            ..RecordOpts::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Idle,
    Recording,
    Busy,
}

enum Job {
    Started(Result<Value, String>),
    Stopped(Result<Value, String>),
}

static JOB: Mutex<Option<Job>> = Mutex::new(None);

struct App {
    hwnd: HWND,
    root: PathBuf,
    settings: TraySettings,
    icons: [HICON; 3],
    look: Look,
    tip: String,
    recording: Option<PathBuf>,
    busy: Option<&'static str>,
    last_video: Option<PathBuf>,
    taskbar_created: u32,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static PROMOTE_TICKS: std::cell::Cell<u32> = const { std::cell::Cell::new(10) };
}

/// Windows 11 hides new tray icons in the ^ overflow. On first run (no user choice recorded yet)
/// mark ours as shown on the taskbar, exactly like Settings > Taskbar > Other system tray icons.
/// Never overrides an explicit choice. Returns true once the entry was found.
fn promote_if_unset() -> bool {
    use windows::core::PWSTR;
    use windows::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, KEY_READ, KEY_SET_VALUE, REG_DWORD, RRF_RT_REG_DWORD};
    let Ok(me) = std::env::current_exe() else { return false };
    let me = me.to_string_lossy().to_lowercase();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!("Control Panel\\NotifyIconSettings"), None, KEY_READ | KEY_SET_VALUE, &mut key).is_err() {
            return false;
        }
        let mut found = false;
        let mut i = 0;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, i, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None).is_err() {
                break;
            }
            i += 1;
            let sub = PCWSTR(name.as_ptr());
            let mut path = [0u16; 1024];
            let mut size = (path.len() * 2) as u32;
            if RegGetValueW(key, sub, w!("ExecutablePath"), RRF_RT_REG_SZ, None, Some(path.as_mut_ptr().cast()), Some(&mut size)).is_err() {
                continue;
            }
            if crate::util::from_wide(&path).to_lowercase() != me {
                continue;
            }
            found = true;
            let unset = RegGetValueW(key, sub, w!("IsPromoted"), RRF_RT_REG_DWORD, None, None, None).is_err();
            if unset {
                let one: u32 = 1;
                let _ = RegSetKeyValueW(key, sub, w!("IsPromoted"), REG_DWORD.0, Some((&one as *const u32).cast()), 4);
            }
        }
        let _ = RegCloseKey(key);
        found
    }
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn settings_path(root: &Path) -> PathBuf {
    root.join("tray-settings.json")
}

/// Last-resort error display for the windowless app.
pub fn fatal(msg: &str) {
    let text = wide(msg);
    unsafe {
        MessageBoxW(None, PCWSTR(text.as_ptr()), w!("screenrec"), MB_ICONERROR | MB_OK);
    }
}

pub fn run() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // One tray icon per user session.
        let _mutex = CreateMutexW(None, true, w!("Local\\screenrec-tray-singleton"))?;
        if windows::Win32::Foundation::GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }

        let root = control::default_root();
        std::fs::create_dir_all(&root)?;
        let settings: TraySettings = read_json(&settings_path(&root))
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let hinst = GetModuleHandleW(None)?;
        let class = w!("screenrec_tray_window");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        // A hidden top-level window (not message-only) so the popup menu can take focus.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0), class, w!("screenrec"), WS_OVERLAPPED,
            0, 0, 0, 0, None, None, Some(hinst.into()), None,
        )?;

        let size = GetSystemMetrics(SM_CXSMICON).max(16);
        let icons = [
            make_icon(size, Look::Idle)?,
            make_icon(size, Look::Recording)?,
            make_icon(size, Look::Busy)?,
        ];
        let app = App {
            hwnd,
            root,
            settings,
            icons,
            look: Look::Idle,
            tip: "screenrec".into(),
            recording: None,
            busy: None,
            last_video: None,
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
        };
        add_icon(&app);
        APP.with(|a| *a.borrow_mut() = Some(app));
        refresh();
        SetTimer(Some(hwnd), TIMER_ID, 1000, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        with_app(|app| {
            remove_icon(app);
            for i in app.icons {
                let _ = DestroyIcon(i);
            }
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Notification icon
// ---------------------------------------------------------------------------------------------

fn copy_wide(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn nid(app: &App) -> NOTIFYICONDATAW {
    let mut n = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: app.hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_TRAY,
        hIcon: app.icons[app.look as usize],
        ..Default::default()
    };
    copy_wide(&mut n.szTip, &app.tip);
    n
}

fn add_icon(app: &App) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid(app));
    }
}

fn remove_icon(app: &App) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid(app));
    }
}

fn hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// Re-read the shared recorder state (also picks up recordings started by agents / the CLI).
fn refresh() {
    with_app(|app| {
        let active = control::active(&app.root);
        app.recording = active.as_ref().map(|(_, d)| d.clone());
        let (look, tip) = if let Some(b) = app.busy {
            (Look::Busy, format!("screenrec - {b}"))
        } else if let Some((_, dir)) = &active {
            let st = read_json(&dir.join("status.json")).unwrap_or(Value::Null);
            let elapsed = st["elapsed_s"].as_f64().unwrap_or(0.0);
            let fps = st["video"]["fps_now"].as_f64().unwrap_or(0.0);
            let inputs = st["inputs"]["events"].as_u64().unwrap_or(0);
            (Look::Recording, format!("screenrec - REC {}\n{fps:.0} fps, {inputs} inputs\nClick to stop", hms(elapsed)))
        } else {
            (Look::Idle, format!("screenrec - ready ({} fps, quality {})\nClick to record, right-click for options", app.settings.fps, app.settings.quality))
        };
        if look != app.look || tip != app.tip {
            app.look = look;
            app.tip = tip;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid(app));
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Menu
// ---------------------------------------------------------------------------------------------

fn append(menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str) {
    let w = wide(text);
    unsafe {
        let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
    }
}

fn flag(on: bool, f: MENU_ITEM_FLAGS) -> MENU_ITEM_FLAGS {
    if on { f } else { MENU_ITEM_FLAGS(0) }
}

fn startup_enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

fn set_startup(on: bool) -> Result<()> {
    unsafe {
        if on {
            let exe = std::env::current_exe()?;
            let cmd = wide(&format!("\"{}\"", exe.display()));
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, REG_SZ.0, Some(cmd.as_ptr().cast()), (cmd.len() * 2) as u32)
                .ok()?;
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE);
        }
    }
    Ok(())
}

unsafe fn build_menu(app: &App) -> Result<HMENU> {
    unsafe {
        let m = CreatePopupMenu()?;
        let recording = app.recording.is_some();
        let busy = app.busy.is_some();
        let toggle = match (app.busy, recording) {
            (Some(b), _) => format!("{b}..."),
            (None, true) => "Stop recording\tClick".to_string(),
            (None, false) => "Start recording\tClick".to_string(),
        };
        append(m, MF_STRING | flag(busy, MF_GRAYED), ID_TOGGLE, &toggle);
        let _ = SetMenuDefaultItem(m, ID_TOGGLE as u32, 0);
        if let Some(dir) = &app.recording {
            let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            append(m, MF_STRING | MF_GRAYED, 0, &format!("Recording to {name}"));
        }
        append(m, MF_SEPARATOR, 0, "");

        // Settings apply to the next recording; locked while one runs.
        let lock = flag(recording || busy, MF_GRAYED);
        let s = &app.settings;

        let mon = CreatePopupMenu()?;
        let monitors = displays::enumerate().map(|(_, m)| m).unwrap_or_default();
        append(mon, MF_STRING | flag(s.monitor == "primary", MF_CHECKED), ID_MON, "Primary monitor");
        for (i, mo) in monitors.iter().enumerate() {
            let label = format!(
                "{i}: {} - {}x{} @ {} Hz{}",
                mo.name, mo.width, mo.height, mo.refresh_hz, if mo.primary { " (primary)" } else { "" }
            );
            append(mon, MF_STRING | flag(s.monitor == i.to_string(), MF_CHECKED), ID_MON + 1 + i, &label);
        }
        append(m, MF_POPUP | lock, mon.0 as usize, "Monitor");

        let fps = CreatePopupMenu()?;
        for (i, f) in FPS.iter().enumerate() {
            append(fps, MF_STRING | flag(s.fps == *f, MF_CHECKED), ID_FPS + i, &format!("{f} fps"));
        }
        append(m, MF_POPUP | lock, fps.0 as usize, &format!("Frame rate ({} fps)", s.fps));

        let q = CreatePopupMenu()?;
        for (i, (name, v)) in QUALITY.iter().enumerate() {
            append(q, MF_STRING | flag(s.quality == *v, MF_CHECKED), ID_QUALITY + i, &format!("{name} ({v})"));
        }
        let qname = QUALITY.iter().find(|(_, v)| *v == s.quality).map_or("Custom", |(n, _)| n);
        append(m, MF_POPUP | lock, q.0 as usize, &format!("Quality ({qname})"));

        let c = CreatePopupMenu()?;
        for (i, (name, codec)) in CODECS.iter().enumerate() {
            append(c, MF_STRING | flag(s.codec == *codec, MF_CHECKED), ID_CODEC + i, name);
        }
        append(m, MF_POPUP | lock, c.0 as usize, "Codec");
        append(m, MF_STRING | lock | flag(s.cursor, MF_CHECKED), ID_CURSOR, "Show mouse cursor in video");
        append(m, MF_STRING | lock | flag(s.overlay, MF_CHECKED), ID_OVERLAY, "Show keys, clicks and pad buttons in video");
        append(m, MF_STRING | lock | flag(s.stop_button, MF_CHECKED), ID_STOP_BUTTON, "Show Stop button on screen");
        append(m, MF_STRING | lock | flag(s.border, MF_CHECKED), ID_BORDER, "Mark recorded screen with red corners");
        append(m, MF_SEPARATOR, 0, "");

        append(m, MF_STRING, ID_OPEN_ROOT, "Open recordings folder");
        let last = last_video(app);
        append(m, MF_STRING | flag(last.is_none(), MF_GRAYED), ID_OPEN_LAST, "Play last recording");
        append(m, MF_SEPARATOR, 0, "");
        append(m, MF_STRING | flag(startup_enabled(), MF_CHECKED), ID_STARTUP, "Start with Windows");
        append(m, MF_STRING, ID_EXIT, if recording { "Exit (recording keeps running)" } else { "Exit" });
        Ok(m)
    }
}

fn last_video(app: &App) -> Option<PathBuf> {
    if let Some(v) = &app.last_video {
        return Some(v.clone());
    }
    control::sessions(&app.root).ok()?.into_iter().find_map(|d| {
        let v = d.join("video.mp4");
        v.exists().then_some(v)
    })
}

fn show_menu(hwnd: HWND) {
    // Build with a short borrow: TrackPopupMenu runs a modal loop that re-enters wndproc.
    let Some(Ok(menu)) = with_app(|app| unsafe { build_menu(app) }) else { return };
    let mut pt = POINT::default();
    let cmd = unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let r = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        r.0 as usize
    };
    if cmd != 0 {
        command(cmd);
    }
}

/// Rename a finished session folder (from the toast's name field). Returns the folder's path
/// afterwards (the old one if nothing changed or the rename failed).
fn rename_session(dir: &Path, wanted: &str) -> Option<PathBuf> {
    let current = dir.file_name()?.to_string_lossy().to_string();
    // Windows also rejects names ending in a dot or space.
    let clean: String = wanted.trim().trim_end_matches(['.', ' ']).to_string();
    if clean.is_empty() || clean == current {
        return Some(dir.to_path_buf());
    }
    let parent = dir.parent()?;
    let mut target = parent.join(&clean);
    let mut n = 2;
    while target.exists() {
        target = parent.join(format!("{clean} ({n})"));
        n += 1;
    }
    match std::fs::rename(dir, &target) {
        Ok(()) => {
            let sj = target.join("session.json");
            if let Ok(mut v) = read_json(&sj) {
                v["dir"] = serde_json::json!(target);
                v["renamed_from"] = serde_json::json!(current);
                let _ = write_json_atomic(&sj, &v);
            }
            with_app(|app| {
                if app.last_video.as_ref().is_some_and(|p| p.starts_with(dir)) {
                    app.last_video = Some(target.join("video.mp4"));
                }
            });
            Some(target)
        }
        Err(e) => {
            toast::show(
                Kind::Error,
                "Could not rename the recording",
                &format!("{e}. It is still called {current}."),
                Some(dir.to_path_buf()),
            );
            Some(dir.to_path_buf())
        }
    }
}

pub fn open_path(path: &Path) {
    let p = wide(&path.to_string_lossy());
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(p.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

fn command(cmd: usize) {
    let mut save = false;
    let mut exit = false;
    with_app(|app| {
        match cmd {
            ID_TOGGLE => toggle(app),
            ID_OPEN_ROOT => open_path(&app.root),
            ID_OPEN_LAST => {
                if let Some(v) = last_video(app) {
                    open_path(&v);
                }
            }
            ID_STARTUP => {
                if let Err(e) = set_startup(!startup_enabled()) {
                    toast::show(Kind::Error, "Could not change the startup setting", &e.to_string(), None);
                }
            }
            ID_EXIT => exit = true,
            ID_CURSOR => {
                app.settings.cursor = !app.settings.cursor;
                save = true;
            }
            ID_OVERLAY => {
                app.settings.overlay = !app.settings.overlay;
                save = true;
            }
            ID_STOP_BUTTON => {
                app.settings.stop_button = !app.settings.stop_button;
                save = true;
            }
            ID_BORDER => {
                app.settings.border = !app.settings.border;
                save = true;
            }
            c if c == ID_MON => {
                app.settings.monitor = "primary".into();
                save = true;
            }
            c if (ID_MON + 1..ID_MON + 100).contains(&c) => {
                app.settings.monitor = (c - ID_MON - 1).to_string();
                save = true;
            }
            c if (ID_FPS..ID_FPS + FPS.len()).contains(&c) => {
                app.settings.fps = FPS[c - ID_FPS];
                save = true;
            }
            c if (ID_QUALITY..ID_QUALITY + QUALITY.len()).contains(&c) => {
                app.settings.quality = QUALITY[c - ID_QUALITY].1;
                save = true;
            }
            c if (ID_CODEC..ID_CODEC + CODECS.len()).contains(&c) => {
                app.settings.codec = CODECS[c - ID_CODEC].1;
                save = true;
            }
            _ => {}
        }
        if save {
            let _ = write_json_atomic(&settings_path(&app.root), &app.settings);
        }
        if exit {
            unsafe {
                let _ = DestroyWindow(app.hwnd);
            }
        }
    });
    refresh();
}

/// Start or stop on a worker thread (stopping waits for files to finalize) so the UI stays live.
fn toggle(app: &mut App) {
    if app.busy.is_some() {
        return;
    }
    let root = app.root.clone();
    let hwnd = app.hwnd.0 as isize;
    let done = move |job: Job| {
        *JOB.lock().unwrap() = Some(job);
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_JOB_DONE, WPARAM(0), LPARAM(0));
        }
    };
    if control::active(&root).is_some() {
        app.busy = Some("Saving");
        std::thread::spawn(move || done(Job::Stopped(control::stop(&root, None, 120.0).map_err(|e| format!("{e:#}")))));
    } else {
        app.busy = Some("Starting");
        let opts = app.settings.opts();
        std::thread::spawn(move || done(Job::Started(control::start(&root, &opts, 30.0).map_err(|e| format!("{e:#}")))));
    }
}

fn job_done() {
    let Some(job) = JOB.lock().unwrap().take() else { return };
    with_app(|app| {
        app.busy = None;
        match job {
            Job::Started(Ok(v)) => {
                let errors = v["errors"].as_array().map(|a| a.len()).unwrap_or(0);
                let dir = v["dir"].as_str().map(PathBuf::from);
                if errors > 0 {
                    // Recording runs, but something (e.g. video) failed: say so.
                    let first = v["errors"][0].as_str().unwrap_or("").to_string();
                    toast::show(Kind::Error, &format!("Recording with {errors} problem(s)"), &first, dir);
                } else if !app.settings.stop_button && !app.settings.border {
                    // The Stop pill / red corners already make it obvious; only toast without them.
                    let mon = &v["monitor"];
                    let text = format!(
                        "{} ({}x{}) at {} fps. Click the tray icon to stop.",
                        mon["name"].as_str().unwrap_or("screen"), mon["width"], mon["height"], v["settings"]["fps"]
                    );
                    toast::show(Kind::Recording, "Recording started", &text, None);
                }
            }
            Job::Stopped(Ok(v)) => {
                let dir = PathBuf::from(v["dir"].as_str().unwrap_or_default());
                let video = dir.join("video.mp4");
                app.last_video = video.exists().then_some(video);
                let text = format!(
                    "{}  ·  {} frames  ·  {} inputs",
                    hms(v["duration_s"].as_f64().unwrap_or(0.0)),
                    v["video"]["frames"].as_u64().unwrap_or(0),
                    v["inputs"]["events"].as_u64().unwrap_or(0),
                );
                let (kind, title) = if v["state"] == "completed" {
                    (Kind::Saved, "Recording saved")
                } else {
                    (Kind::Error, "Recording saved with problems")
                };
                // Name field: whatever is typed is applied when the toast closes; no confirmation.
                let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let target = dir.clone();
                toast::show_with_name(kind, title, &text, Some(dir), &name, Box::new(move |new| rename_session(&target, &new)));
            }
            Job::Started(Err(e)) => toast::show(Kind::Error, "Could not start recording", &e, None),
            Job::Stopped(Err(e)) => toast::show(Kind::Error, "Could not stop recording", &e, None),
        }
    });
    refresh();
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match (lp.0 as u32) & 0xFFFF {
                // Left-click toggles recording (ignored while starting/saving, so a double-click
                // cannot start and immediately stop); right-click opens the menu.
                WM_LBUTTONUP => command(ID_TOGGLE),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER => {
            refresh();
            PROMOTE_TICKS.with(|n| {
                let left = n.get();
                if left > 0 {
                    n.set(left - 1);
                    // Explorer registers the icon's settings entry shortly after NIM_ADD.
                    if left == 1 || promote_if_unset() {
                        n.set(0);
                    }
                }
            });
            LRESULT(0)
        }
        WM_JOB_DONE => {
            job_done();
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // Explorer restarted: put the icon back.
            if with_app(|app| msg == app.taskbar_created && msg != 0).unwrap_or(false) {
                with_app(|app| add_icon(app));
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Icons, drawn at runtime at the system's small-icon size (crisp at any DPI)
// ---------------------------------------------------------------------------------------------

fn make_icon(size: i32, look: Look) -> Result<HICON> {
    let n = size as usize;
    let (fill, fill_r): ([u8; 3], f32) = match look {
        Look::Idle => ([0x8a, 0x8a, 0x8a], 0.50),      // grey dot
        Look::Recording => ([0xe5, 0x1a, 0x1a], 0.62), // big red dot
        Look::Busy => ([0xf0, 0xa0, 0x20], 0.50),      // amber dot
    };
    let c = (n as f32 - 1.0) / 2.0;
    let outer = n as f32 / 2.0 - 0.5;
    let ring = (n as f32 * 0.09).max(1.2);
    let dot = outer * fill_r;
    let cover = |d: f32, r: f32| (r - d + 0.5).clamp(0.0, 1.0); // anti-aliased disc coverage
    let mut bgra = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            // White ring (visible on dark and light taskbars thanks to a dark outer edge).
            let ring_a = (cover(d, outer) - cover(d, outer - ring)).clamp(0.0, 1.0);
            let dot_a = cover(d, dot);
            let edge_a = (cover(d, outer + 0.0) - cover(d, outer - 0.6)).clamp(0.0, 1.0) * 0.6;
            let (mut r, mut g, mut b, mut a) = (0f32, 0f32, 0f32, 0f32);
            let mut over = |cr: f32, cg: f32, cb: f32, ca: f32| {
                let na = ca + a * (1.0 - ca);
                if na > 0.0 {
                    r = (cr * ca + r * a * (1.0 - ca)) / na;
                    g = (cg * ca + g * a * (1.0 - ca)) / na;
                    b = (cb * ca + b * a * (1.0 - ca)) / na;
                }
                a = na;
            };
            over(240.0, 240.0, 240.0, ring_a);
            over(40.0, 40.0, 40.0, edge_a);
            over(fill[0] as f32, fill[1] as f32, fill[2] as f32, dot_a);
            let o = (y * n + x) * 4;
            bgra[o] = b as u8;
            bgra[o + 1] = g as u8;
            bgra[o + 2] = r as u8;
            bgra[o + 3] = (a * 255.0).round() as u8;
        }
    }
    let mask = vec![0u8; n.div_ceil(16) * 2 * n];
    let hinst = unsafe { GetModuleHandleW(None)? };
    unsafe { CreateIcon(Some(hinst.into()), size, size, 1, 32, mask.as_ptr(), bgra.as_ptr()) }.map_err(|e| anyhow!("CreateIcon: {e}"))
}
