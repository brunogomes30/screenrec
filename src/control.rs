//! Background control for agents and scripts: start / stop / status / list.

use crate::clock::now_ns;
use crate::session::{active_file, new_session_dir, RecordOpts};
use crate::util::{read_json, write_json_atomic};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, SetHandleInformation, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, STILL_ACTIVE};
use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

pub fn default_root() -> PathBuf {
    if let Ok(d) = std::env::var("SCREENREC_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Videos").join("screenrec")
}

/// The `screenrec.exe` CLI: this executable, or the one next to it (when called from the tray app).
pub fn cli_exe() -> Result<PathBuf> {
    let me = std::env::current_exe()?;
    if me.file_stem().is_some_and(|s| s.eq_ignore_ascii_case("screenrec")) {
        return Ok(me);
    }
    let sibling = me.with_file_name("screenrec.exe");
    if sibling.exists() {
        Ok(sibling)
    } else {
        bail!("screenrec.exe not found next to {}", me.display())
    }
}

pub fn pid_alive(pid: u32) -> bool {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        ok && code == STILL_ACTIVE.0 as u32
    }
}

/// The running session, if any (stale markers from crashed recorders are ignored).
pub fn active(root: &Path) -> Option<(u32, PathBuf)> {
    let a = read_json(&active_file(root)).ok()?;
    let pid = a["pid"].as_u64()? as u32;
    let dir = PathBuf::from(a["dir"].as_str()?);
    pid_alive(pid).then_some((pid, dir))
}

/// "latest" / None -> newest session; an existing path -> itself; otherwise a folder name in root.
pub fn resolve_session(root: &Path, arg: Option<&str>) -> Result<PathBuf> {
    match arg {
        None | Some("latest") | Some("") => sessions(root)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("no sessions in {}", root.display())),
        Some(s) => {
            let p = PathBuf::from(s);
            if p.join("session.json").exists() {
                return Ok(p);
            }
            let p = root.join(s);
            if p.join("session.json").exists() {
                return Ok(p);
            }
            bail!("no session {s:?} (looked in {})", root.display())
        }
    }
}

/// Session folders, newest first.
pub fn sessions(root: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = match std::fs::read_dir(root) {
        Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.join("session.json").exists()).collect(),
        Err(_) => vec![],
    };
    v.sort();
    v.reverse();
    Ok(v)
}

pub fn start(root: &Path, opts: &RecordOpts, wait_s: f64) -> Result<Value> {
    if let Some((pid, dir)) = active(root) {
        bail!("already recording (pid {pid}, {}); run `screenrec stop` first", dir.display());
    }
    std::fs::create_dir_all(root)?;
    let dir = new_session_dir(root, opts.name.as_deref())?;
    write_json_atomic(&dir.join("settings.json"), opts)?;
    let log = std::fs::File::create(dir.join("recorder.log"))?;
    let exe = cli_exe()?;
    // Windows hands every inheritable handle to the child, including our own stdout/stderr. If
    // those are a caller's pipe (`$(screenrec start)`, an agent's shell tool), the long-lived
    // recorder would hold the pipe open and the caller would wait until recording stops.
    unsafe {
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if let Ok(h) = GetStdHandle(id) {
                if !h.is_invalid() && !h.0.is_null() {
                    let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
                }
            }
        }
    }
    let spawn = |flags: u32| {
        Command::new(&exe)
            .arg("--root")
            .arg(root)
            .arg("record")
            .arg("--session-dir")
            .arg(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log.try_clone()?))
            .creation_flags(flags)
            .spawn()
    };
    // Break away from the caller's job object so the recorder outlives the shell / agent tool
    // call that started it; fall back if the job forbids breakaway.
    let child = spawn(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB)
        .or_else(|_| spawn(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP))
        .context("spawning background recorder")?;
    let pid = child.id();

    let deadline = now_ns() + (wait_s * 1e9) as i64;
    loop {
        if let Ok(s) = read_json(&dir.join("session.json")) {
            match s["state"].as_str() {
                Some("recording") => {
                    return Ok(json!({
                        "ok": true, "state": "recording", "pid": pid, "dir": dir,
                        "errors": s["errors"], "monitor": s["monitor"], "settings": s["settings"],
                    }))
                }
                Some(st) if st.starts_with("completed") => return Ok(json!({ "ok": false, "state": st, "dir": dir, "session": s })),
                _ => {}
            }
        }
        if !pid_alive(pid) {
            let log = std::fs::read_to_string(dir.join("recorder.log")).unwrap_or_default();
            bail!("recorder exited during startup: {}", log.trim());
        }
        if now_ns() > deadline {
            return Ok(json!({ "ok": true, "state": "starting", "pid": pid, "dir": dir, "note": "still starting; poll `screenrec status`" }));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn stop(root: &Path, session: Option<&str>, timeout_s: f64) -> Result<Value> {
    let (pid, dir) = match session {
        Some(s) => {
            let dir = resolve_session(root, Some(s))?;
            let pid = read_json(&dir.join("session.json"))?["pid"].as_u64().unwrap_or(0) as u32;
            (pid, dir)
        }
        None => active(root).ok_or_else(|| anyhow!("nothing is recording"))?,
    };
    std::fs::write(dir.join("STOP"), b"stop")?;
    let deadline = now_ns() + (timeout_s * 1e9) as i64;
    loop {
        let s = read_json(&dir.join("session.json")).unwrap_or(Value::Null);
        let state = s["state"].as_str().unwrap_or("");
        if state.starts_with("completed") {
            return Ok(s);
        }
        if !pid_alive(pid) {
            let mut s = s;
            s["state"] = json!("crashed");
            s["note"] = json!("recorder process exited without finalizing; files are still readable (fragmented mp4, jsonl)");
            return Ok(s);
        }
        if now_ns() > deadline {
            bail!("recorder (pid {pid}) did not finish within {timeout_s}s; it is still finalizing in {}", dir.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn status(root: &Path) -> Result<Value> {
    match active(root) {
        Some((pid, dir)) => {
            let mut st = read_json(&dir.join("status.json"))
                .or_else(|_| read_json(&dir.join("session.json")))
                .unwrap_or_else(|_| json!({}));
            st["recording"] = json!(true);
            st["pid"] = json!(pid);
            st["dir"] = json!(dir);
            Ok(st)
        }
        None => Ok(json!({ "recording": false, "root": root, "latest": sessions(root)?.first() })),
    }
}

pub fn list(root: &Path, limit: usize) -> Result<Value> {
    let mut out = vec![];
    for dir in sessions(root)?.into_iter().take(limit) {
        let s = read_json(&dir.join("session.json")).unwrap_or(Value::Null);
        out.push(json!({
            "name": dir.file_name().map(|n| n.to_string_lossy().to_string()),
            "dir": dir,
            "state": s["state"],
            "started_utc": s["started_utc"],
            "duration_s": s["duration_s"],
            "frames": s["video"]["frames"],
            "input_events": s["inputs"]["events"],
        }));
    }
    Ok(json!({ "root": root, "sessions": out }))
}
