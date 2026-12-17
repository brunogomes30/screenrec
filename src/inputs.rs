//! Input capture: every keyboard, mouse, HID game controller and XInput controller event.
//!
//! Design for "never skip an input":
//! * Raw Input (RIDEV_INPUTSINK), not low-level hooks. Windows silently unhooks a WH_*_LL hook whose
//!   callback exceeds LowLevelHooksTimeout; Raw Input has no such timeout. Reports queue up for this
//!   thread and are read in order, so a stall can only delay timestamps, never drop events.
//! * Every mouse report is recorded at the device's polling rate (relative deltas, so games that
//!   lock the cursor are covered), plus the cursor position.
//! * The capture thread runs at THREAD_PRIORITY_HIGHEST and only parses + sends into an unbounded
//!   channel. Formatting and disk I/O happen on a separate writer thread.
//! * Input injected by software (SendInput: remote tools, automation, agents) has no source
//!   device and is recorded with `"dev":0`.

use crate::clock::now_ns;
use crate::keynames::{key_name, resolve_vk};
use crate::overlay::{OvEvent, OvKind, OverlaySender, PAD_BUTTONS};
use crate::util::from_wide;
use anyhow::{anyhow, Result};
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, SetThreadPriority,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::XboxController::{XInputGetState, XINPUT_STATE};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, RegisterRawInputDevices, HRAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RIDEV_DEVNOTIFY, RIDEV_INPUTSINK, RIDEV_REMOVE, RIDI_DEVICENAME, RID_INPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, PostThreadMessageW,
    RegisterClassExW, EVENT_SYSTEM_FOREGROUND, HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE,
    WINEVENT_OUTOFCONTEXT, WM_INPUT, WM_INPUT_DEVICE_CHANGE, WM_QUIT, WNDCLASSEXW,
};

const HDR: usize = std::mem::size_of::<RAWINPUTHEADER>(); // 24 on x64

enum Ev {
    Key { t: i64, down: bool, vk: u16, sc: u16, e0: bool, e1: bool, repeat: bool, dev: u32 },
    Move { t: i64, dx: i32, dy: i32, x: i32, y: i32, dev: u32, src: u8 },
    MoveAbs { t: i64, ax: i32, ay: i32, vd: bool, x: i32, y: i32, dev: u32, src: u8 },
    Button { t: i64, button: &'static str, down: bool, x: i32, y: i32, dev: u32, src: u8 },
    Wheel { t: i64, horizontal: bool, delta: i16, x: i32, y: i32, dev: u32 },
    Hid { t: i64, dev: u32, data: Vec<u8> },
    Device { t: i64, dev: u32, action: &'static str, kind: &'static str, name: String },
    Focus { t: i64, hwnd: isize, pid: u32, exe: String, title: String, rect: [i32; 4] },
    Pad { t: i64, pad: u32, pkt: u32, buttons: u16, lt: u8, rt: u8, lx: i16, ly: i16, rx: i16, ry: i16 },
    PadConnect { t: i64, pad: u32, connected: bool },
    Error { t: i64, msg: String },
    Stop,
}

impl Ev {
    fn kind(&self) -> &'static str {
        match self {
            Ev::Key { .. } => "key",
            Ev::Move { .. } | Ev::MoveAbs { .. } => "move",
            Ev::Button { .. } => "button",
            Ev::Wheel { .. } => "wheel",
            Ev::Hid { .. } => "hid",
            Ev::Device { .. } => "device",
            Ev::Focus { .. } => "focus",
            Ev::Pad { .. } | Ev::PadConnect { .. } => "gamepad",
            Ev::Error { .. } => "error",
            Ev::Stop => "stop",
        }
    }
}

#[derive(Default)]
pub struct InputShared {
    pub count: AtomicU64,
    pub by_type: Mutex<BTreeMap<&'static str, u64>>,
    pub devices: AtomicU64,
    thread_id: AtomicU32,
}

pub struct InputRecorder {
    pub shared: Arc<InputShared>,
    tx: Sender<Ev>,
    capture: Option<JoinHandle<()>>,
    pad: Option<JoinHandle<()>>,
    pad_stop: Arc<AtomicBool>,
    writer: Option<JoinHandle<std::io::Result<()>>>,
}

impl InputRecorder {
    pub fn start(path: &Path, t0_ns: i64, gamepads: bool, overlay: Option<OverlaySender>) -> Result<Self> {
        let (tx, rx) = unbounded::<Ev>();
        let shared = Arc::new(InputShared::default());
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let writer = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("input-writer".into())
                .spawn(move || writer_loop(rx, BufWriter::with_capacity(1 << 20, file), t0_ns, shared))?
        };
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let capture = {
            let (tx, shared, ov) = (tx.clone(), shared.clone(), overlay.clone());
            std::thread::Builder::new()
                .name("raw-input".into())
                .spawn(move || capture_thread(tx, shared, gamepads, ov, ready_tx))?
        };
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| anyhow!("input capture did not start"))?
            .map_err(|e| anyhow!("input capture failed: {e}"))?;
        let pad_stop = Arc::new(AtomicBool::new(false));
        let pad = if gamepads {
            let (tx, stop, ov) = (tx.clone(), pad_stop.clone(), overlay.clone());
            Some(std::thread::Builder::new().name("xinput".into()).spawn(move || xinput_loop(tx, stop, ov))?)
        } else {
            None
        };
        Ok(Self { shared, tx, capture: Some(capture), pad, pad_stop, writer: Some(writer) })
    }

    /// Stops capture after every already-queued event is read, then flushes and fsyncs the file.
    pub fn stop(mut self) -> Result<()> {
        let tid = self.shared.thread_id.load(Ordering::SeqCst);
        // WM_QUIT is only returned by GetMessage once the queue holds nothing else, so every
        // pending WM_INPUT is processed first.
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(h) = self.capture.take() {
            let _ = h.join();
        }
        self.pad_stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.pad.take() {
            let _ = h.join();
        }
        let _ = self.tx.send(Ev::Stop);
        if let Some(h) = self.writer.take() {
            h.join().map_err(|_| anyhow!("input writer panicked"))??;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------------------------

fn writer_loop(rx: Receiver<Ev>, mut w: BufWriter<std::fs::File>, t0: i64, shared: Arc<InputShared>) -> std::io::Result<()> {
    let mut local: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut pending = 0u64;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Ev::Stop) => break,
            Ok(ev) => {
                write_event(&mut w, &ev, t0)?;
                *local.entry(ev.kind()).or_default() += 1;
                pending += 1;
                // Drain whatever else is queued before publishing counters.
                while let Ok(ev) = rx.try_recv() {
                    if let Ev::Stop = ev {
                        return finish(w, &shared, &local, pending);
                    }
                    write_event(&mut w, &ev, t0)?;
                    *local.entry(ev.kind()).or_default() += 1;
                    pending += 1;
                }
                publish(&shared, &local, &mut pending);
            }
            Err(RecvTimeoutError::Timeout) => w.flush()?,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    finish(w, &shared, &local, pending)
}

fn publish(shared: &InputShared, local: &BTreeMap<&'static str, u64>, pending: &mut u64) {
    shared.count.fetch_add(*pending, Ordering::Relaxed);
    *pending = 0;
    if let Ok(mut m) = shared.by_type.try_lock() {
        m.clone_from(local);
    }
}

fn finish(mut w: BufWriter<std::fs::File>, shared: &InputShared, local: &BTreeMap<&'static str, u64>, mut pending: u64) -> std::io::Result<()> {
    w.flush()?;
    w.get_ref().sync_all()?;
    publish(shared, local, &mut pending);
    *shared.by_type.lock().unwrap() = local.clone();
    Ok(())
}

fn b(v: bool) -> &'static str {
    if v { "true" } else { "false" }
}

fn src(s: u8) -> &'static str {
    match s {
        1 => ",\"src\":\"touch\"",
        2 => ",\"src\":\"pen\"",
        _ => "",
    }
}

fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn write_event(w: &mut impl Write, ev: &Ev, t0: i64) -> std::io::Result<()> {
    let ts = |t: i64| (t - t0) as f64 / 1e9;
    match ev {
        Ev::Key { t, down, vk, sc, e0, e1, repeat, dev } => writeln!(
            w,
            r#"{{"t":{:.6},"type":"key","action":"{}","key":"{}","vk":{vk},"sc":{sc},"e0":{},"e1":{},"repeat":{},"dev":{dev}}}"#,
            ts(*t), if *down { "down" } else { "up" }, key_name(*vk, *e0), b(*e0), b(*e1), b(*repeat)
        ),
        Ev::Move { t, dx, dy, x, y, dev, src: s } => writeln!(
            w, r#"{{"t":{:.6},"type":"move","dx":{dx},"dy":{dy},"x":{x},"y":{y},"dev":{dev}{}}}"#, ts(*t), src(*s)
        ),
        Ev::MoveAbs { t, ax, ay, vd, x, y, dev, src: s } => writeln!(
            w,
            r#"{{"t":{:.6},"type":"move","abs":true,"ax":{ax},"ay":{ay},"virtual_desktop":{},"x":{x},"y":{y},"dev":{dev}{}}}"#,
            ts(*t), b(*vd), src(*s)
        ),
        Ev::Button { t, button, down, x, y, dev, src: s } => writeln!(
            w,
            r#"{{"t":{:.6},"type":"button","button":"{button}","action":"{}","x":{x},"y":{y},"dev":{dev}{}}}"#,
            ts(*t), if *down { "down" } else { "up" }, src(*s)
        ),
        Ev::Wheel { t, horizontal, delta, x, y, dev } => writeln!(
            w,
            r#"{{"t":{:.6},"type":"wheel","axis":"{}","delta":{delta},"x":{x},"y":{y},"dev":{dev}}}"#,
            ts(*t), if *horizontal { "h" } else { "v" }
        ),
        Ev::Hid { t, dev, data } => {
            let mut hex = String::with_capacity(data.len() * 2);
            for byte in data {
                use std::fmt::Write as _;
                let _ = write!(hex, "{byte:02x}");
            }
            writeln!(w, r#"{{"t":{:.6},"type":"hid","dev":{dev},"data":"{hex}"}}"#, ts(*t))
        }
        Ev::Device { t, dev, action, kind, name } => writeln!(
            w, r#"{{"t":{:.6},"type":"device","action":"{action}","dev":{dev},"kind":"{kind}","name":{}}}"#, ts(*t), js(name)
        ),
        Ev::Focus { t, hwnd, pid, exe, title, rect } => writeln!(
            w,
            r#"{{"t":{:.6},"type":"focus","hwnd":{hwnd},"pid":{pid},"exe":{},"title":{},"rect":[{},{},{},{}]}}"#,
            ts(*t), js(exe), js(title), rect[0], rect[1], rect[2], rect[3]
        ),
        Ev::Pad { t, pad, pkt, buttons, lt, rt, lx, ly, rx, ry } => writeln!(
            w,
            r#"{{"t":{:.6},"type":"gamepad","pad":{pad},"pkt":{pkt},"buttons":{buttons},"lt":{lt},"rt":{rt},"lx":{lx},"ly":{ly},"rx":{rx},"ry":{ry}}}"#,
            ts(*t)
        ),
        Ev::PadConnect { t, pad, connected } => writeln!(
            w, r#"{{"t":{:.6},"type":"gamepad_connect","pad":{pad},"connected":{}}}"#, ts(*t), b(*connected)
        ),
        Ev::Error { t, msg } => writeln!(w, r#"{{"t":{:.6},"type":"error","msg":{}}}"#, ts(*t), js(msg)),
        Ev::Stop => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------
// Raw Input capture thread
// ---------------------------------------------------------------------------------------------

struct Capture {
    tx: Sender<Ev>,
    ov: Option<OverlaySender>,
    shared: Arc<InputShared>,
    devices: HashMap<isize, u32>,
    keys_down: HashSet<(u16, u16)>,
    last_hid: HashMap<u32, Vec<u8>>,
    buf: Vec<u64>, // u64 for alignment
}

thread_local! {
    // The foreground WinEvent callback runs on this same thread (WINEVENT_OUTOFCONTEXT).
    static FOCUS_TX: RefCell<Option<Sender<Ev>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

unsafe extern "system" fn on_foreground(_h: HWINEVENTHOOK, _e: u32, hwnd: HWND, _o: i32, _c: i32, _t: u32, _ms: u32) {
    let t = now_ns();
    FOCUS_TX.with(|tx| {
        if let Some(tx) = tx.borrow().as_ref() {
            if let Some(ev) = focus_event(hwnd, t) {
                let _ = tx.send(ev);
            }
        }
    });
}

fn focus_event(hwnd: HWND, t: i64) -> Option<Ev> {
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        let mut title = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut title).max(0) as usize;
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        Some(Ev::Focus {
            t,
            hwnd: hwnd.0 as isize,
            pid,
            exe: process_exe(pid),
            title: String::from_utf16_lossy(&title[..n]),
            rect: [r.left, r.top, r.right, r.bottom],
        })
    }
}

pub fn process_exe(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        full.rsplit('\\').next().unwrap_or(&full).to_string()
    }
}

#[inline]
fn rd_u16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
#[inline]
fn rd_u32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
#[inline]
fn rd_i32(b: &[u8], o: usize) -> i32 { i32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
#[inline]
fn rd_u64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

const MOUSE_BUTTONS: [(u16, &str, bool); 10] = [
    (0x0001, "left", true), (0x0002, "left", false),
    (0x0004, "right", true), (0x0008, "right", false),
    (0x0010, "middle", true), (0x0020, "middle", false),
    (0x0040, "x1", true), (0x0080, "x1", false),
    (0x0100, "x2", true), (0x0200, "x2", false),
];

impl Capture {
    /// Overlay feed: never blocks; if the video thread falls behind, cosmetic events are dropped.
    fn show(&self, t: i64, kind: OvKind) {
        if let Some(ov) = &self.ov {
            let _ = ov.try_send(OvEvent { t, kind });
        }
    }

    fn dev(&mut self, handle: isize, t: i64, kind: &'static str) -> u32 {
        if handle == 0 {
            return 0;
        }
        if let Some(&d) = self.devices.get(&handle) {
            return d;
        }
        let d = self.devices.len() as u32 + 1;
        self.devices.insert(handle, d);
        self.shared.devices.store(self.devices.len() as u64, Ordering::Relaxed);
        let mut name = [0u16; 512];
        let mut size = name.len() as u32;
        unsafe {
            GetRawInputDeviceInfoW(Some(HANDLE(handle as *mut _)), RIDI_DEVICENAME, Some(name.as_mut_ptr().cast()), &mut size);
        }
        let _ = self.tx.send(Ev::Device { t, dev: d, action: "seen", kind, name: from_wide(&name) });
        d
    }

    fn cursor() -> (i32, i32) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        (p.x, p.y)
    }

    fn on_input(&mut self, h: HRAWINPUT, t: i64) {
        let mut size = (self.buf.len() * 8) as u32;
        let mut n = unsafe { GetRawInputData(h, RID_INPUT, Some(self.buf.as_mut_ptr().cast()), &mut size, HDR as u32) };
        if n == u32::MAX {
            let mut need = 0u32;
            unsafe { GetRawInputData(h, RID_INPUT, None, &mut need, HDR as u32) };
            self.buf.resize(need as usize / 8 + 2, 0);
            size = (self.buf.len() * 8) as u32;
            n = unsafe { GetRawInputData(h, RID_INPUT, Some(self.buf.as_mut_ptr().cast()), &mut size, HDR as u32) };
            if n == u32::MAX {
                let _ = self.tx.send(Ev::Error { t, msg: "GetRawInputData failed".into() });
                return;
            }
        }
        // Move the buffer out so the handlers can borrow `self` mutably (no per-event allocation).
        let buf = std::mem::take(&mut self.buf);
        {
            let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), n as usize) };
            let hdev = rd_u64(bytes, 8) as isize;
            match rd_u32(bytes, 0) {
                0 => self.mouse(bytes, hdev, t),
                1 => self.keyboard(bytes, hdev, t),
                2 => self.hid(bytes, hdev, t),
                _ => {}
            }
        }
        self.buf = buf;
    }

    fn mouse(&mut self, b: &[u8], hdev: isize, t: i64) {
        let flags = rd_u16(b, HDR);
        let bflags = rd_u16(b, HDR + 4);
        let bdata = rd_u16(b, HDR + 6) as i16;
        let lx = rd_i32(b, HDR + 12);
        let ly = rd_i32(b, HDR + 16);
        let extra = rd_u32(b, HDR + 20);
        let dev = self.dev(hdev, t, "mouse");
        let (x, y) = Self::cursor();
        // MI_WP_SIGNATURE: mouse input synthesized from pen / touch.
        let src = if extra & 0xFFFF_FF00 == 0xFF51_5700 { if extra & 0x80 != 0 { 2 } else { 1 } } else { 0 };
        if flags & 1 != 0 {
            let _ = self.tx.send(Ev::MoveAbs { t, ax: lx, ay: ly, vd: flags & 2 != 0, x, y, dev, src });
        } else if lx != 0 || ly != 0 {
            let _ = self.tx.send(Ev::Move { t, dx: lx, dy: ly, x, y, dev, src });
        }
        if bflags != 0 {
            for (bit, button, down) in MOUSE_BUTTONS {
                if bflags & bit != 0 {
                    let _ = self.tx.send(Ev::Button { t, button, down, x, y, dev, src });
                    self.show(t, OvKind::Mouse { button, down, x, y });
                }
            }
            if bflags & 0x0400 != 0 {
                let _ = self.tx.send(Ev::Wheel { t, horizontal: false, delta: bdata, x, y, dev });
                self.show(t, OvKind::Wheel { delta: bdata, horizontal: false });
            }
            if bflags & 0x0800 != 0 {
                let _ = self.tx.send(Ev::Wheel { t, horizontal: true, delta: bdata, x, y, dev });
                self.show(t, OvKind::Wheel { delta: bdata, horizontal: true });
            }
        }
    }

    fn keyboard(&mut self, b: &[u8], hdev: isize, t: i64) {
        let make = rd_u16(b, HDR);
        let flags = rd_u16(b, HDR + 2);
        let vkey = rd_u16(b, HDR + 6);
        let dev = self.dev(hdev, t, "keyboard");
        let (up, e0, e1) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
        let vk = resolve_vk(vkey, make, e0);
        let ident = (make | if e0 { 0x100 } else { 0 } | if e1 { 0x200 } else { 0 }, vk);
        let repeat = if up {
            self.keys_down.remove(&ident);
            false
        } else {
            !self.keys_down.insert(ident)
        };
        let _ = self.tx.send(Ev::Key { t, down: !up, vk, sc: make, e0, e1, repeat, dev });
        if !repeat && vk != 0xFF {
            self.show(t, OvKind::Key { vk, name: key_name(vk, e0).into_owned(), down: !up });
        }
    }

    fn hid(&mut self, b: &[u8], hdev: isize, t: i64) {
        let size = rd_u32(b, HDR) as usize;
        let count = rd_u32(b, HDR + 4) as usize;
        let dev = self.dev(hdev, t, "hid");
        let base = HDR + 8;
        for i in 0..count {
            let (s, e) = (base + i * size, base + (i + 1) * size);
            if e > b.len() {
                break;
            }
            let report = &b[s..e];
            if self.last_hid.get(&dev).is_some_and(|last| last == report) {
                continue; // identical consecutive report: no new information
            }
            self.last_hid.insert(dev, report.to_vec());
            let _ = self.tx.send(Ev::Hid { t, dev, data: report.to_vec() });
        }
    }
}

fn register(hwnd: HWND, gamepads: bool, remove: bool) -> windows::core::Result<()> {
    let mut usages = vec![(1u16, 2u16), (1, 6)]; // mouse, keyboard
    if gamepads {
        usages.extend([(1, 4), (1, 5), (1, 8)]); // joystick, gamepad, multi-axis controller
    }
    let devs: Vec<RAWINPUTDEVICE> = usages
        .iter()
        .map(|&(page, usage)| RAWINPUTDEVICE {
            usUsagePage: page,
            usUsage: usage,
            dwFlags: if remove { RIDEV_REMOVE } else { RIDEV_INPUTSINK | RIDEV_DEVNOTIFY },
            hwndTarget: if remove { HWND::default() } else { hwnd },
        })
        .collect();
    unsafe { RegisterRawInputDevices(&devs, std::mem::size_of::<RAWINPUTDEVICE>() as u32) }
}

fn capture_thread(
    tx: Sender<Ev>,
    shared: Arc<InputShared>,
    gamepads: bool,
    ov: Option<OverlaySender>,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let setup = || -> windows::core::Result<HWND> {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            shared.thread_id.store(GetCurrentThreadId(), Ordering::SeqCst);
            let hinst = GetModuleHandleW(None)?;
            let class = w!("screenrec_raw_input");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0), class, w!("screenrec input"), WINDOW_STYLE(0),
                0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(hinst.into()), None,
            )?;
            register(hwnd, gamepads, false)?;
            Ok(hwnd)
        }
    };
    let hwnd = match setup() {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    FOCUS_TX.with(|f| *f.borrow_mut() = Some(tx.clone()));
    let hook = unsafe {
        SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT)
    };
    if let Some(ev) = focus_event(unsafe { GetForegroundWindow() }, now_ns()) {
        let _ = tx.send(ev);
    }
    let mut cap = Capture {
        tx,
        ov,
        shared,
        devices: HashMap::new(),
        keys_down: HashSet::new(),
        last_hid: HashMap::new(),
        buf: vec![0u64; 8192],
    };
    let _ = ready.send(Ok(()));

    let mut msg = MSG::default();
    loop {
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if r == 0 || r == -1 {
            break;
        }
        match msg.message {
            WM_INPUT => cap.on_input(HRAWINPUT(msg.lParam.0 as *mut _), now_ns()),
            WM_INPUT_DEVICE_CHANGE => {
                let t = now_ns();
                let handle = msg.lParam.0;
                if msg.wParam.0 == 1 {
                    cap.dev(handle, t, "device");
                } else if msg.wParam.0 == 2 {
                    let dev = cap.devices.get(&handle).copied().unwrap_or(0);
                    let _ = cap.tx.send(Ev::Device { t, dev, action: "removed", kind: "device", name: String::new() });
                }
            }
            _ => {}
        }
        unsafe { DispatchMessageW(&msg) };
    }
    unsafe {
        if !hook.is_invalid() {
            let _ = UnhookWinEvent(hook);
        }
        let _ = register(hwnd, gamepads, true);
        let _ = DestroyWindow(hwnd);
    }
    FOCUS_TX.with(|f| *f.borrow_mut() = None);
}

// ---------------------------------------------------------------------------------------------
// XInput (Xbox-style controllers mostly do not produce Raw Input)
// ---------------------------------------------------------------------------------------------

/// Polls connected pads every 1 ms; every packet-number change is an event. `pkt` lets consumers
/// verify nothing was skipped (consecutive packets differ by 1 when the pad reports <= 1 kHz).
fn xinput_loop(tx: Sender<Ev>, stop: Arc<AtomicBool>, ov: Option<OverlaySender>) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let mut connected = [false; 4];
    let mut last_pkt = [u32::MAX; 4];
    let mut last_buttons = [0u16; 4];
    let mut last_triggers = [(false, false); 4];
    let mut next_probe = [std::time::Instant::now(); 4];
    while !stop.load(Ordering::Relaxed) {
        let now = std::time::Instant::now();
        for i in 0..4u32 {
            let iu = i as usize;
            if !connected[iu] && now < next_probe[iu] {
                continue;
            }
            let mut st = XINPUT_STATE::default();
            let r = unsafe { XInputGetState(i, &mut st) };
            let t = now_ns();
            if r == 0 {
                if !connected[iu] {
                    connected[iu] = true;
                    let _ = tx.send(Ev::PadConnect { t, pad: i, connected: true });
                }
                if st.dwPacketNumber != last_pkt[iu] {
                    last_pkt[iu] = st.dwPacketNumber;
                    let g = st.Gamepad;
                    if let Some(ov) = &ov {
                        let (now_b, prev_b) = (g.wButtons.0, last_buttons[iu]);
                        for (bit, name) in PAD_BUTTONS {
                            if (now_b ^ prev_b) & bit != 0 {
                                let _ = ov.try_send(OvEvent { t, kind: OvKind::Pad { pad: i, button: name, down: now_b & bit != 0 } });
                            }
                        }
                        // Triggers count as pressed past half travel.
                        let trig = (g.bLeftTrigger > 128, g.bRightTrigger > 128);
                        let prev = last_triggers[iu];
                        if trig.0 != prev.0 {
                            let _ = ov.try_send(OvEvent { t, kind: OvKind::Pad { pad: i, button: "LT", down: trig.0 } });
                        }
                        if trig.1 != prev.1 {
                            let _ = ov.try_send(OvEvent { t, kind: OvKind::Pad { pad: i, button: "RT", down: trig.1 } });
                        }
                        last_triggers[iu] = trig;
                    }
                    last_buttons[iu] = g.wButtons.0;
                    let _ = tx.send(Ev::Pad {
                        t, pad: i, pkt: st.dwPacketNumber, buttons: g.wButtons.0, lt: g.bLeftTrigger,
                        rt: g.bRightTrigger, lx: g.sThumbLX, ly: g.sThumbLY, rx: g.sThumbRX, ry: g.sThumbRY,
                    });
                }
            } else {
                if connected[iu] {
                    connected[iu] = false;
                    last_pkt[iu] = u32::MAX;
                    let _ = tx.send(Ev::PadConnect { t, pad: i, connected: false });
                }
                // XInputGetState on an empty slot is slow; probe empty slots rarely.
                next_probe[iu] = now + Duration::from_secs(1);
            }
        }
        std::thread::sleep(if connected.iter().any(|&c| c) { Duration::from_millis(1) } else { Duration::from_millis(250) });
    }
}
