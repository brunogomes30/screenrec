//! Post-recording analysis: `summary` and `events` (agent-friendly JSON).

use crate::util::read_json;
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct FrameRow {
    pub segment: u32,
    pub frame: u64,
    pub t: f64,
    pub content_t: f64,
    pub video_time: f64,
    pub new: bool,
}

pub fn load_frames(dir: &Path) -> Result<Vec<FrameRow>> {
    let f = match std::fs::File::open(dir.join("frames.csv")) {
        Ok(f) => f,
        Err(_) => return Ok(vec![]),
    };
    let mut rows = Vec::new();
    for line in BufReader::new(f).lines() {
        let line = line?;
        let p: Vec<&str> = line.split(',').collect();
        if p.len() < 6 || p[0] == "segment" {
            continue;
        }
        let (Ok(segment), Ok(frame), Ok(t), Ok(content_t), Ok(video_time)) =
            (p[0].parse(), p[1].parse(), p[2].parse(), p[3].parse(), p[4].parse())
        else {
            continue;
        };
        rows.push(FrameRow { segment, frame, t, content_t, video_time, new: p[5] == "1" });
    }
    Ok(rows)
}

/// Index of the last frame sampled at or before `t` (what was on screen at that moment).
pub fn frame_at(frames: &[FrameRow], t: f64) -> Option<usize> {
    if frames.is_empty() {
        return None;
    }
    let i = frames.partition_point(|f| f.t <= t);
    Some(i.saturating_sub(1))
}

pub fn segment_file(session: &Value, segment: u32) -> String {
    session["video"]["segments"][segment as usize]["file"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| if segment == 0 { "video.mp4".into() } else { format!("video_{segment:03}.mp4") })
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn dist(mut v: Vec<f64>) -> Value {
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let avg = v.iter().sum::<f64>() / v.len() as f64;
    let r = |x: f64| (x * 100.0).round() / 100.0;
    json!({ "avg": r(avg), "p50": r(pct(&v, 0.5)), "p95": r(pct(&v, 0.95)), "max": r(*v.last().unwrap()), "min": r(v[0]) })
}

fn for_each_jsonl(path: &Path, mut f: impl FnMut(Value)) -> Result<()> {
    let Ok(file) = std::fs::File::open(path) else { return Ok(()) };
    for line in BufReader::with_capacity(1 << 20, file).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            f(v);
        }
    }
    Ok(())
}

pub fn summary(dir: &Path) -> Result<Value> {
    let session = read_json(&dir.join("session.json")).context("not a session folder")?;
    let duration = session["duration_s"].as_f64().unwrap_or(0.0);

    // ---- inputs
    let mut by_type: BTreeMap<String, u64> = BTreeMap::new();
    let mut keys: HashMap<String, u64> = HashMap::new();
    let mut buttons: BTreeMap<String, u64> = BTreeMap::new();
    let (mut wheel_v, mut wheel_h) = (0i64, 0i64);
    let (mut move_events, mut mouse_counts) = (0u64, 0f64);
    let mut injected = 0u64;
    let mut key_downs = 0u64;
    let mut focus: Vec<(f64, String, String)> = vec![];
    let (mut first_t, mut last_t) = (f64::MAX, 0f64);
    for_each_jsonl(&dir.join("inputs.jsonl"), |v| {
        let ty = v["type"].as_str().unwrap_or("?").to_string();
        let t = v["t"].as_f64().unwrap_or(0.0);
        if matches!(ty.as_str(), "key" | "move" | "button" | "wheel" | "gamepad" | "hid") {
            first_t = first_t.min(t);
            last_t = last_t.max(t);
            if v["dev"].as_u64() == Some(0) {
                injected += 1;
            }
        }
        match ty.as_str() {
            "key" if v["action"] == "down" && v["repeat"] == false => {
                key_downs += 1;
                *keys.entry(v["key"].as_str().unwrap_or("?").to_string()).or_default() += 1;
            }
            "button" if v["action"] == "down" => {
                *buttons.entry(v["button"].as_str().unwrap_or("?").to_string()).or_default() += 1;
            }
            "wheel" => {
                let d = v["delta"].as_i64().unwrap_or(0);
                if v["axis"] == "h" { wheel_h += d } else { wheel_v += d }
            }
            "move" if v.get("dx").is_some() => {
                move_events += 1;
                let (dx, dy) = (v["dx"].as_f64().unwrap_or(0.0), v["dy"].as_f64().unwrap_or(0.0));
                mouse_counts += (dx * dx + dy * dy).sqrt();
            }
            "focus" => focus.push((t, v["exe"].as_str().unwrap_or("").into(), v["title"].as_str().unwrap_or("").into())),
            _ => {}
        }
        *by_type.entry(ty).or_default() += 1;
    })?;
    let mut top_keys: Vec<(String, u64)> = keys.into_iter().collect();
    top_keys.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    top_keys.truncate(25);
    let mut app_time: HashMap<String, f64> = HashMap::new();
    for (i, (t, exe, _)) in focus.iter().enumerate() {
        let end = focus.get(i + 1).map_or(duration.max(*t), |n| n.0);
        *app_time.entry(exe.clone()).or_default() += (end - t).max(0.0);
    }
    let mut apps: Vec<(String, f64)> = app_time.into_iter().collect();
    apps.sort_by(|a, b| b.1.total_cmp(&a.1));
    let inputs = json!({
        "events": by_type.values().sum::<u64>(),
        "by_type": by_type,
        "key_presses": key_downs,
        "top_keys": top_keys.iter().map(|(k, n)| json!([k, n])).collect::<Vec<_>>(),
        "mouse_buttons": buttons,
        "wheel_notches": { "vertical": wheel_v as f64 / 120.0, "horizontal": wheel_h as f64 / 120.0 },
        "mouse_move_events": move_events,
        "mouse_travel_counts": mouse_counts.round(),
        "injected_events": injected,
        "first_input_t": if first_t == f64::MAX { Value::Null } else { json!(first_t) },
        "last_input_t": if last_t == 0.0 { Value::Null } else { json!(last_t) },
        "focus_changes": focus.len(),
        "time_by_app_s": apps.iter().map(|(a, s)| json!([a, (s * 10.0).round() / 10.0])).collect::<Vec<_>>(),
        "windows": focus.iter().take(50).map(|(t, exe, title)| json!({"t": t, "exe": exe, "title": title})).collect::<Vec<_>>(),
    });

    // ---- stats
    let (mut cpu, mut cpu_util, mut ram, mut ram_mb, mut rec) = (vec![], vec![], vec![], vec![], vec![]);
    let mut gpu_util: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut gpu_vram: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut gpu_engines: BTreeMap<String, BTreeMap<String, Vec<f64>>> = BTreeMap::new();
    let mut samples = 0u64;
    for_each_jsonl(&dir.join("stats.jsonl"), |v| {
        samples += 1;
        if let Some(x) = v["cpu"].as_f64() { cpu.push(x) }
        if let Some(x) = v["cpu_utility"].as_f64() { cpu_util.push(x) }
        if let Some(x) = v["ram_pct"].as_f64() { ram.push(x) }
        if let Some(x) = v["ram_used_mb"].as_f64() { ram_mb.push(x) }
        if let Some(x) = v["recorder_cpu"].as_f64() { rec.push(x) }
        for g in v["gpus"].as_array().into_iter().flatten() {
            let name = format!("{} [{}]", g["name"].as_str().unwrap_or("?"), g["luid"].as_str().unwrap_or(""));
            gpu_util.entry(name.clone()).or_default().push(g["util"].as_f64().unwrap_or(0.0));
            gpu_vram.entry(name.clone()).or_default().push(g["vram_used_mb"].as_f64().unwrap_or(0.0));
            if let Some(e) = g["engines"].as_object() {
                for (k, val) in e {
                    gpu_engines.entry(name.clone()).or_default().entry(k.clone()).or_default().push(val.as_f64().unwrap_or(0.0));
                }
            }
        }
    })?;
    let gpus: Vec<Value> = gpu_util
        .into_iter()
        .map(|(name, u)| {
            let engines: Map<String, Value> = gpu_engines
                .remove(&name)
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, v)| v.iter().any(|x| *x > 0.0))
                .map(|(k, v)| (k, dist(v)))
                .collect();
            json!({ "gpu": name, "util": dist(u), "vram_used_mb": dist(gpu_vram.remove(&name).unwrap_or_default()), "busy_engines": engines })
        })
        .collect();
    let stats = json!({
        "samples": samples,
        "cpu_pct": dist(cpu),
        "cpu_utility_pct": dist(cpu_util),
        "ram_pct": dist(ram),
        "ram_used_mb": dist(ram_mb),
        "gpus": gpus,
        "recorder_cpu_pct": dist(rec),
    });

    // ---- video timing
    let frames = load_frames(dir)?;
    let fps = session["settings"]["fps"].as_f64().unwrap_or(30.0);
    let mut gaps = vec![];
    let mut stale = vec![];
    for w in frames.windows(2) {
        if w[0].segment == w[1].segment {
            gaps.push((w[1].t - w[0].t) * 1000.0);
        }
    }
    // Only frames with new pixels: on a static screen the shown content is legitimately old.
    for f in frames.iter().filter(|f| f.new) {
        stale.push((f.t - f.content_t) * 1000.0);
    }
    let long_gaps = gaps.iter().filter(|g| **g > 1500.0 / fps).count();
    let video = json!({
        "info": session["video"],
        "frame_interval_ms": dist(gaps),
        "frames_late_or_dropped": long_gaps,
        "new_content_age_ms": dist(stale),
        "new_content_pct": if frames.is_empty() { Value::Null } else {
            json!(((frames.iter().filter(|f| f.new).count() as f64 / frames.len() as f64) * 1000.0).round() / 10.0)
        },
    });

    Ok(json!({
        "dir": dir,
        "state": session["state"],
        "started_utc": session["started_utc"],
        "duration_s": duration,
        "monitor": session["monitor"],
        "settings": session["settings"],
        "video": video,
        "inputs": inputs,
        "stats": stats,
        "errors": session["errors"],
    }))
}

pub struct EventFilter {
    pub types: Vec<String>,
    pub from: Option<f64>,
    pub to: Option<f64>,
    pub limit: usize,
    pub with_frame: bool,
}

/// Streams matching events as JSON lines to stdout. Returns (printed, matched).
pub fn events(dir: &Path, f: &EventFilter) -> Result<(usize, usize)> {
    let session = read_json(&dir.join("session.json"))?;
    let frames = if f.with_frame { load_frames(dir)? } else { vec![] };
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let (mut printed, mut matched) = (0usize, 0usize);
    for_each_jsonl(&dir.join("inputs.jsonl"), |mut v| {
        let t = v["t"].as_f64().unwrap_or(0.0);
        if f.from.is_some_and(|a| t < a) || f.to.is_some_and(|b| t > b) {
            return;
        }
        if !f.types.is_empty() && !f.types.iter().any(|ty| v["type"].as_str() == Some(ty.as_str())) {
            return;
        }
        matched += 1;
        if printed >= f.limit {
            return;
        }
        if f.with_frame {
            v["frame"] = Value::Null; // before the first frame (encoder start-up) or no video
            if let Some(i) = frame_at(&frames, t).filter(|&i| frames[i].t <= t) {
                let fr = &frames[i];
                v["frame"] = json!({
                    "file": segment_file(&session, fr.segment),
                    "segment": fr.segment,
                    "index": fr.frame,
                    "video_time": fr.video_time,
                    "frame_t": fr.t,
                });
            }
        }
        let _ = writeln!(out, "{v}");
        printed += 1;
    })?;
    out.flush()?;
    Ok((printed, matched))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_lookup() {
        let fr = |t: f64| FrameRow { segment: 0, frame: 0, t, content_t: t, video_time: t, new: true };
        let v = vec![fr(0.0), fr(0.033), fr(0.066)];
        assert_eq!(frame_at(&v, 0.05), Some(1));
        assert_eq!(frame_at(&v, -1.0), Some(0));
        assert_eq!(frame_at(&v, 10.0), Some(2));
        assert_eq!(frame_at(&[], 1.0), None);
    }
}
