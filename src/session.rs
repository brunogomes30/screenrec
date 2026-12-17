//! One recording session: starts inputs, stats and video, keeps `status.json` live, stops cleanly.

use crate::clock::{folder_stamp_local, now_ns, unix_ms, utc_iso};
use crate::displays;
use crate::inputs::InputRecorder;
use crate::overlay;
use crate::stopbutton::StopButton;
use crate::stats::{StatsSampler, MIN_INTERVAL};
use crate::util::{read_json, write_json_atomic};
use crate::video::{self, Codec, VideoConfig, VideoShared};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::core::BOOL;
use windows::Win32::System::Console::SetConsoleCtrlHandler;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(clap::Args, Serialize, Deserialize, Clone, Debug)]
pub struct RecordOpts {
    /// Video frame rate (1-240).
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=240))]
    pub fps: u32,
    /// Video quality 1-100 (higher = sharper, bigger files).
    #[arg(long, default_value_t = 70, value_parser = clap::value_parser!(u32).range(1..=100))]
    pub quality: u32,
    /// Fixed target bitrate in Mbit/s instead of quality-based rate control.
    #[arg(long)]
    pub bitrate: Option<f64>,
    /// Video codec.
    #[arg(long, value_enum, default_value_t = Codec::H264)]
    pub codec: Codec,
    /// Monitor to record: "primary", an index from `screenrec monitors`, or a device like DISPLAY2.
    #[arg(long, default_value = "primary")]
    pub monitor: String,
    /// Do not draw the mouse cursor into the video (inputs still record cursor positions).
    #[arg(long)]
    pub no_cursor: bool,
    /// Seconds between CPU/RAM/GPU samples (minimum 1; PDH rate counters are unreliable faster).
    #[arg(long, default_value_t = 1.0)]
    pub stats_interval: f64,
    /// Stop automatically after this many seconds.
    #[arg(long)]
    pub duration: Option<f64>,
    /// Session name suffix for the folder (letters, digits, - and _).
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long)]
    pub no_video: bool,
    #[arg(long)]
    pub no_inputs: bool,
    #[arg(long)]
    pub no_stats: bool,
    /// Skip game controllers (Raw Input HID + XInput).
    #[arg(long)]
    pub no_gamepads: bool,
    /// Do not draw keystrokes, clicks and gamepad presses into the video.
    #[arg(long)]
    #[serde(default)]
    pub no_input_overlay: bool,
    /// Do not show the floating Stop button (bottom-right of the recorded monitor; never in the video).
    #[arg(long)]
    #[serde(default)]
    pub no_stop_button: bool,
    /// Do not mark the recorded monitor with red corner brackets (they are never in the video).
    #[arg(long)]
    #[serde(default)]
    pub no_border: bool,
}

impl Default for RecordOpts {
    fn default() -> Self {
        Self {
            fps: 30,
            quality: 70,
            bitrate: None,
            codec: Codec::H264,
            monitor: "primary".into(),
            no_cursor: false,
            stats_interval: 1.0,
            duration: None,
            name: None,
            no_video: false,
            no_inputs: false,
            no_stats: false,
            no_gamepads: false,
            no_input_overlay: false,
            no_stop_button: false,
            no_border: false,
        }
    }
}

static CTRL_C: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn ctrl_handler(_: u32) -> BOOL {
    CTRL_C.store(true, Ordering::SeqCst);
    BOOL(1)
}

pub fn new_session_dir(root: &Path, name: Option<&str>) -> Result<PathBuf> {
    let mut base = folder_stamp_local();
    if let Some(n) = name {
        let clean: String = n.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        if !clean.is_empty() {
            base = format!("{base}_{clean}");
        }
    }
    let mut dir = root.join(&base);
    let mut i = 1;
    while dir.exists() {
        dir = root.join(format!("{base}_{i}"));
        i += 1;
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

pub fn active_file(root: &Path) -> PathBuf {
    root.join("active.json")
}

/// Run a recording in this process until stopped (STOP file, Ctrl+C, or --duration).
pub fn record(root: &Path, dir: &Path, opts: &RecordOpts, print_progress: bool) -> Result<Value> {
    if opts.no_video && opts.no_inputs && opts.no_stats {
        bail!("nothing to record (all of --no-video, --no-inputs, --no-stats given)");
    }
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
    }
    let (adapters, monitors) = displays::enumerate()?;
    let monitor = displays::pick(&monitors, Some(&opts.monitor))?;
    let gpu_names: HashMap<String, String> = adapters.iter().map(|a| (a.luid.clone(), a.name.clone())).collect();

    let t0 = now_ns();
    let started_ms = unix_ms();
    let stop_file = dir.join("STOP");
    let _ = std::fs::remove_file(&stop_file);
    let mut errors: Vec<String> = Vec::new();

    let mut session = json!({
        "schema": SCHEMA_VERSION,
        "app": format!("screenrec {}", env!("CARGO_PKG_VERSION")),
        "state": "starting",
        "pid": std::process::id(),
        "dir": dir,
        "started_utc": utc_iso(started_ms),
        "started_unix_ms": started_ms,
        "clock": "t = seconds since session start on the QueryPerformanceCounter clock (shared by video, inputs and stats)",
        "settings": opts,
        "monitor": monitor,
        "adapters": adapters,
        "files": {},
    });
    write_json_atomic(&dir.join("session.json"), &session)?;
    let active = json!({ "pid": std::process::id(), "dir": dir, "started_unix_ms": started_ms });
    write_json_atomic(&active_file(root), &active)?;

    // Input overlay: the input thread feeds presses to the video thread (cosmetic, lossy-safe).
    let (ov_tx, ov_rx) = if !opts.no_video && !opts.no_inputs && !opts.no_input_overlay {
        let (tx, rx) = overlay::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // Inputs first, so nothing that happens while video spins up is missed.
    let inputs = if opts.no_inputs {
        None
    } else {
        match InputRecorder::start(&dir.join("inputs.jsonl"), t0, !opts.no_gamepads, ov_tx) {
            Ok(r) => Some(r),
            Err(e) => {
                errors.push(format!("inputs: {e:#}"));
                None
            }
        }
    };
    let stats = if opts.no_stats {
        None
    } else {
        match StatsSampler::start(&dir.join("stats.jsonl"), t0, opts.stats_interval, gpu_names) {
            Ok(s) => Some(s),
            Err(e) => {
                errors.push(format!("stats: {e:#}"));
                None
            }
        }
    };
    let video_stop = Arc::new(AtomicBool::new(false));
    let video_shared = Arc::new(VideoShared::default());
    let video_thread = if opts.no_video {
        None
    } else {
        let cfg = VideoConfig {
            fps: opts.fps,
            quality: opts.quality,
            bitrate_mbps: opts.bitrate,
            codec: opts.codec,
            cursor: !opts.no_cursor,
        };
        let h = video::spawn(cfg, monitor.clone(), dir.to_path_buf(), t0, video_stop.clone(), video_shared.clone(), ov_rx);
        let deadline = now_ns() + 10_000_000_000;
        while !video_shared.started.load(Ordering::SeqCst) && !video_shared.finished.load(Ordering::SeqCst) && now_ns() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(h)
    };

    let mut video_error_reported = false;
    let check_video_error = |errors: &mut Vec<String>, reported: &mut bool| {
        if !*reported {
            if let Some(e) = video_shared.error.lock().unwrap().clone() {
                errors.push(format!("video: {e}"));
                *reported = true;
            }
        }
    };
    check_video_error(&mut errors, &mut video_error_reported);

    session["state"] = json!("recording");
    session["errors"] = json!(errors);
    write_json_atomic(&dir.join("session.json"), &session)?;

    let stop_clicked = Arc::new(AtomicBool::new(false));
    let on_screen = !opts.no_video && (!opts.no_stop_button || !opts.no_border);
    let stop_button = on_screen.then(|| StopButton::spawn(&monitor, t0, stop_clicked.clone(), !opts.no_stop_button, !opts.no_border));

    let stop_reason;
    let mut last_status = 0i64;
    let mut last_frames = 0u64;
    let mut last_frames_t = now_ns();
        loop {
        std::thread::sleep(Duration::from_millis(50));
        let now = now_ns();
        let elapsed = (now - t0) as f64 / 1e9;
        if stop_file.exists() {
            stop_reason = "STOP file";
            break;
        }
        if stop_clicked.load(Ordering::SeqCst) {
            stop_reason = "stop button";
            break;
        }
        if CTRL_C.load(Ordering::SeqCst) {
            stop_reason = "Ctrl+C";
            break;
        }
        if opts.duration.is_some_and(|d| elapsed >= d) {
            stop_reason = "duration reached";
            break;
        }
        check_video_error(&mut errors, &mut video_error_reported);
        if now - last_status >= 1_000_000_000 {
            let frames = video_shared.frames.load(Ordering::Relaxed);
            let fps_now = (frames - last_frames) as f64 / ((now - last_frames_t) as f64 / 1e9).max(1e-3);
            last_frames = frames;
            last_frames_t = now;
            last_status = now;
            let status = live_status(&session, elapsed, fps_now, &video_shared, inputs.as_ref(), stats.as_ref(), &errors);
            let _ = write_json_atomic(&dir.join("status.json"), &status);
            if print_progress {
                eprint!(
                    "\r[screenrec] {:>7.1}s  frames {:>6} ({:>5.1} fps, {} dropped)  inputs {:>7}  {}",
                    elapsed,
                    frames,
                    fps_now,
                    video_shared.dropped.load(Ordering::Relaxed),
                    inputs.as_ref().map_or(0, |i| i.shared.count.load(Ordering::Relaxed)),
                    stats
                        .as_ref()
                        .and_then(|s| s.latest.lock().unwrap().clone())
                        .map(|s| format!(
                            "cpu {:.0}%  ram {:.0}%  gpu {}",
                            s.cpu.unwrap_or(0.0),
                            s.ram_pct,
                            s.gpus.iter().filter(|g| g.util > 0.0 || g.vram_used_mb > 0).map(|g| format!("{:.0}%", g.util)).collect::<Vec<_>>().join("/")
                        ))
                        .unwrap_or_default()
                );
            }
        }
    }
    if print_progress {
        eprintln!("\n[screenrec] stopping ({stop_reason})...");
    }

    if let Some(b) = &stop_button {
        b.set_saving();
    }
    session["state"] = json!("stopping");
    let _ = write_json_atomic(&dir.join("session.json"), &session);
    video_stop.store(true, Ordering::SeqCst);
    if let Some(h) = video_thread {
        let _ = h.join();
    }
    check_video_error(&mut errors, &mut video_error_reported);
    let stats_count = stats.as_ref().map_or(0, |s| s.count.load(Ordering::Relaxed));
    if let Some(s) = stats {
        if let Some(e) = s.error.lock().unwrap().clone() {
            errors.push(e);
        }
        s.stop();
    }
    let ended = now_ns();
    let mut input_summary = Value::Null;
    if let Some(i) = inputs {
        let shared = i.shared.clone();
        if let Err(e) = i.stop() {
            errors.push(format!("inputs: {e:#}"));
        }
        input_summary = json!({
            "file": "inputs.jsonl",
            "events": shared.count.load(Ordering::Relaxed),
            "by_type": *shared.by_type.lock().unwrap(),
            "devices": shared.devices.load(Ordering::Relaxed),
        });
    }

    if let Some(b) = stop_button {
        b.close();
    }
    let segments = video_shared.segments.lock().unwrap().clone();
    let duration = (ended - t0) as f64 / 1e9;
    let frames = video_shared.frames.load(Ordering::Relaxed);
    session["state"] = json!(if errors.is_empty() { "completed" } else { "completed_with_errors" });
    session["stop_reason"] = json!(stop_reason);
    session["duration_s"] = json!((duration * 1000.0).round() / 1000.0);
    session["ended_utc"] = json!(utc_iso(started_ms + (duration * 1000.0) as u64));
    session["video"] = if opts.no_video {
        Value::Null
    } else {
        json!({
            "segments": segments,
            "frames": frames,
            "new_frames": video_shared.new_frames.load(Ordering::Relaxed),
            "dropped_ticks": video_shared.dropped.load(Ordering::Relaxed),
            "fps_requested": opts.fps,
            "fps_actual": if duration > 0.0 { ((frames as f64 / duration) * 100.0).round() / 100.0 } else { 0.0 },
            "frames_file": "frames.csv",
        })
    };
    session["inputs"] = input_summary;
    session["stats"] = if opts.no_stats {
        Value::Null
    } else {
        json!({ "file": "stats.jsonl", "samples": stats_count, "interval_s": opts.stats_interval.max(MIN_INTERVAL) })
    };
    session["errors"] = json!(errors);
    write_json_atomic(&dir.join("session.json"), &session)?;
    let _ = std::fs::remove_file(dir.join("status.json"));
    let _ = std::fs::remove_file(&stop_file);
    // Clear the active marker only if it still points at us.
    if let Ok(a) = read_json(&active_file(root)) {
        if a["pid"].as_u64() == Some(std::process::id() as u64) {
            let _ = std::fs::remove_file(active_file(root));
        }
    }
    Ok(session)
}

fn live_status(
    session: &Value,
    elapsed: f64,
    fps_now: f64,
    v: &VideoShared,
    inputs: Option<&InputRecorder>,
    stats: Option<&StatsSampler>,
    errors: &[String],
) -> Value {
    json!({
        "state": "recording",
        "pid": std::process::id(),
        "dir": session["dir"],
        "started_utc": session["started_utc"],
        "elapsed_s": (elapsed * 10.0).round() / 10.0,
        "video": {
            "frames": v.frames.load(Ordering::Relaxed),
            "fps_now": (fps_now * 10.0).round() / 10.0,
            "new_frames": v.new_frames.load(Ordering::Relaxed),
            "dropped_ticks": v.dropped.load(Ordering::Relaxed),
            "segment": *v.current.lock().unwrap(),
            "running": v.started.load(Ordering::Relaxed) && !v.finished.load(Ordering::Relaxed),
        },
        "inputs": inputs.map(|i| json!({
            "events": i.shared.count.load(Ordering::Relaxed),
            "by_type": *i.shared.by_type.lock().unwrap(),
        })),
        "stats": stats.map(|s| json!({
            "samples": s.count.load(Ordering::Relaxed),
            "latest": *s.latest.lock().unwrap(),
        })),
        "errors": errors,
    })
}
