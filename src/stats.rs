//! CPU / RAM / GPU sampler on Windows PDH counters (the same ones Task Manager reads).
//!
//! * CPU  `\Processor Information(*)\% Processor Time` (busy %) and `% Processor Utility`
//!   (Task Manager's frequency-scaled number, can exceed 100 while boosting).
//! * GPU  `\GPU Engine(*)\Utilization Percentage`, summed per physical engine across processes;
//!   adapter utilization = busiest engine (Task Manager's definition). Works for any vendor.
//! * VRAM `\GPU Adapter Memory(*)\Dedicated Usage` / `Shared Usage`.
//! * RAM  GlobalMemoryStatusEx.
//!
//! Rate counters need two samples and Microsoft recommends >= 1 s between collections for
//! reliable values, so 1 s is both the default and the minimum interval. One sample costs a few
//! milliseconds of CPU on one thread.

use crate::clock::now_ns;
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Performance::*;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

pub const MIN_INTERVAL: f64 = 1.0;
const PDH_MORE_DATA: u32 = 0x8000_07D2;
const PDH_FMT_NOCAP100: u32 = 0x0000_8000; // not exported by the windows crate

#[derive(Serialize, Clone, Debug)]
pub struct GpuSample {
    pub name: String,
    pub luid: String,
    pub util: f64,
    pub engines: BTreeMap<String, f64>,
    pub vram_used_mb: u64,
    pub shared_used_mb: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Sample {
    pub t: f64,
    pub dt: f64,
    pub cpu: Option<f64>,
    pub cpu_utility: Option<f64>,
    pub cpu_cores: Vec<f64>,
    pub ram_used_mb: u64,
    pub ram_total_mb: u64,
    pub ram_pct: f64,
    pub commit_used_mb: u64,
    pub commit_limit_mb: u64,
    pub gpus: Vec<GpuSample>,
    /// CPU used by this recorder process, % of the whole machine.
    pub recorder_cpu: f64,
}

struct Query {
    h: PDH_HQUERY,
}

impl Query {
    fn new() -> Result<Self> {
        let mut h = PDH_HQUERY::default();
        let st = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut h) };
        if st != 0 {
            bail!("PdhOpenQuery failed: 0x{st:08X}");
        }
        Ok(Self { h })
    }

    fn add(&self, path: &str) -> Option<PDH_HCOUNTER> {
        let w = crate::util::wide(path);
        let mut c = PDH_HCOUNTER::default();
        let st = unsafe { PdhAddEnglishCounterW(self.h, PCWSTR(w.as_ptr()), 0, &mut c) };
        (st == 0).then_some(c)
    }

    fn collect(&self) {
        unsafe { PdhCollectQueryData(self.h) };
    }

    fn value(c: Option<PDH_HCOUNTER>, fmt: PDH_FMT) -> Option<f64> {
        let c = c?;
        let mut v = PDH_FMT_COUNTERVALUE::default();
        let st = unsafe { PdhGetFormattedCounterValue(c, fmt, None, &mut v) };
        (st == 0 && v.CStatus <= 1).then(|| unsafe { v.Anonymous.doubleValue })
    }

    fn array(c: Option<PDH_HCOUNTER>, fmt: PDH_FMT) -> Vec<(String, f64)> {
        let Some(c) = c else { return vec![] };
        let mut size = 0u32;
        let mut count = 0u32;
        let mut st = unsafe { PdhGetFormattedCounterArrayW(c, fmt, &mut size, &mut count, None) };
        for _ in 0..3 {
            if st != PDH_MORE_DATA || size == 0 {
                return vec![];
            }
            // Buffer holds the item array followed by the instance-name strings; u64 for alignment.
            let mut buf = vec![0u64; (size as usize + 4096) / 8 + 1];
            size = (buf.len() * 8) as u32;
            st = unsafe { PdhGetFormattedCounterArrayW(c, fmt, &mut size, &mut count, Some(buf.as_mut_ptr().cast())) };
            if st == 0 {
                let items = unsafe {
                    std::slice::from_raw_parts(buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W, count as usize)
                };
                return items
                    .iter()
                    .filter(|it| it.FmtValue.CStatus <= 1)
                    .map(|it| unsafe { (it.szName.to_string().unwrap_or_default(), it.FmtValue.Anonymous.doubleValue) })
                    .collect();
            }
        }
        vec![]
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.h) };
    }
}

/// Parse "pid_123_luid_0x00000000_0x0000FE1B_phys_0_eng_3_engtype_VideoEncode".
fn parse_engine(name: &str) -> Option<(String, String, String)> {
    let l = name.find("luid_")? + 5;
    let rest = &name[l..];
    let p = rest.find("_phys_")?;
    let luid = rest[..p].to_ascii_lowercase();
    let rest = &rest[p + 6..];
    let e = rest.find("_eng_")?;
    let phys = &rest[..e];
    let rest = &rest[e + 5..];
    let ty = rest.find("_engtype_")?;
    let eng = &rest[..ty];
    let etype = &rest[ty + 9..];
    Some((luid, format!("{phys}/{eng}"), if etype.is_empty() { "Other".into() } else { etype.to_string() }))
}

fn parse_adapter_luid(name: &str) -> Option<String> {
    let l = name.find("luid_")? + 5;
    let rest = &name[l..];
    let p = rest.find("_phys_").unwrap_or(rest.len());
    Some(rest[..p].to_ascii_lowercase())
}

#[derive(Default)]
struct GpuAgg {
    util: f64,
    engines: BTreeMap<String, f64>,
    vram: u64,
    shared: u64,
}

/// Task-Manager semantics: sum each physical engine over processes; adapter util = max engine.
fn aggregate_engines(items: &[(String, f64)]) -> HashMap<String, GpuAgg> {
    let mut per_engine: HashMap<(String, String), (String, f64)> = HashMap::new();
    for (name, v) in items {
        if let Some((luid, eng, etype)) = parse_engine(name) {
            per_engine.entry((luid, eng)).or_insert((etype, 0.0)).1 += v;
        }
    }
    let mut out: HashMap<String, GpuAgg> = HashMap::new();
    for ((luid, _), (etype, total)) in per_engine {
        let total = total.min(100.0);
        let a = out.entry(luid).or_default();
        a.util = a.util.max(total);
        let e = a.engines.entry(etype).or_insert(0.0);
        *e = e.max(total);
    }
    out
}

fn r1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

pub struct SystemStats {
    q: Query,
    cpu: Option<PDH_HCOUNTER>,
    cpu_util: Option<PDH_HCOUNTER>,
    cores: Option<PDH_HCOUNTER>,
    engine: Option<PDH_HCOUNTER>,
    dedicated: Option<PDH_HCOUNTER>,
    shared: Option<PDH_HCOUNTER>,
    gpu_names: HashMap<String, String>,
    prev_t: i64,
    prev_proc: Option<f64>,
    ncpu: f64,
}

impl SystemStats {
    pub fn new(gpu_names: HashMap<String, String>) -> Result<Self> {
        let q = Query::new()?;
        let s = Self {
            cpu: q.add(r"\Processor Information(_Total)\% Processor Time"),
            cpu_util: q.add(r"\Processor Information(_Total)\% Processor Utility"),
            cores: q.add(r"\Processor Information(*)\% Processor Time"),
            engine: q.add(r"\GPU Engine(*)\Utilization Percentage"),
            dedicated: q.add(r"\GPU Adapter Memory(*)\Dedicated Usage"),
            shared: q.add(r"\GPU Adapter Memory(*)\Shared Usage"),
            q,
            gpu_names,
            prev_t: now_ns(),
            prev_proc: process_cpu_seconds(),
            ncpu: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64,
        };
        s.q.collect(); // prime the rate counters
        Ok(s)
    }

    pub fn sample(&mut self, t0: i64) -> Sample {
        self.q.collect();
        let t = now_ns();
        let dt = (t - self.prev_t) as f64 / 1e9;
        self.prev_t = t;

        let cpu = Query::value(self.cpu, PDH_FMT_DOUBLE).map(|v| r1(v.min(100.0)));
        let cpu_utility = Query::value(self.cpu_util, PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100)).map(r1);
        let mut cores: Vec<(u32, u32, f64)> = Query::array(self.cores, PDH_FMT_DOUBLE)
            .into_iter()
            .filter_map(|(n, v)| {
                let (g, i) = n.split_once(',')?;
                Some((g.parse().ok()?, i.parse().ok()?, r1(v.min(100.0))))
            })
            .collect();
        cores.sort_by_key(|c| (c.0, c.1));

        let mut ms = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        unsafe {
            let _ = GlobalMemoryStatusEx(&mut ms);
        }
        let mb = 1u64 << 20;

        let mut gpus = aggregate_engines(&Query::array(self.engine, PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100)));
        for (counter, dedicated) in [(self.dedicated, true), (self.shared, false)] {
            for (name, v) in Query::array(counter, PDH_FMT_DOUBLE) {
                if let Some(luid) = parse_adapter_luid(&name) {
                    let a = gpus.entry(luid).or_default();
                    if dedicated { a.vram += v as u64 / mb } else { a.shared += v as u64 / mb }
                }
            }
        }
        let mut gpu_list: Vec<GpuSample> = gpus
            .into_iter()
            .filter(|(luid, a)| self.gpu_names.contains_key(luid) || !a.engines.is_empty())
            .map(|(luid, a)| GpuSample {
                name: self.gpu_names.get(&luid).cloned().unwrap_or_else(|| luid.clone()),
                luid,
                util: r1(a.util),
                engines: a.engines.into_iter().map(|(k, v)| (k, r1(v))).collect(),
                vram_used_mb: a.vram,
                shared_used_mb: a.shared,
            })
            .collect();
        gpu_list.sort_by(|a, b| a.name.cmp(&b.name).then(a.luid.cmp(&b.luid)));

        let proc = process_cpu_seconds();
        let recorder_cpu = match (proc, self.prev_proc) {
            (Some(now), Some(prev)) if dt > 0.0 => ((now - prev) / dt / self.ncpu * 10000.0).round() / 100.0,
            _ => 0.0,
        };
        self.prev_proc = proc;

        Sample {
            t: ((t - t0) as f64 / 1e9 * 1e6).round() / 1e6,
            dt: (dt * 1e4).round() / 1e4,
            cpu,
            cpu_utility,
            cpu_cores: cores.into_iter().map(|c| c.2).collect(),
            ram_used_mb: (ms.ullTotalPhys - ms.ullAvailPhys) / mb,
            ram_total_mb: ms.ullTotalPhys / mb,
            ram_pct: r1(100.0 * (ms.ullTotalPhys - ms.ullAvailPhys) as f64 / ms.ullTotalPhys.max(1) as f64),
            commit_used_mb: (ms.ullTotalPageFile - ms.ullAvailPageFile) / mb,
            commit_limit_mb: ms.ullTotalPageFile / mb,
            gpus: gpu_list,
            recorder_cpu,
        }
    }
}

fn process_cpu_seconds() -> Option<f64> {
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).ok()? };
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
    Some(ft(k) + ft(u))
}

pub struct StatsSampler {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    pub latest: Arc<Mutex<Option<Sample>>>,
    pub count: Arc<AtomicU64>,
    pub error: Arc<Mutex<Option<String>>>,
}

impl StatsSampler {
    pub fn start(path: &Path, t0: i64, interval: f64, gpu_names: HashMap<String, String>) -> Result<Self> {
        let interval = interval.max(MIN_INTERVAL);
        let stop = Arc::new(AtomicBool::new(false));
        let latest = Arc::new(Mutex::new(None));
        let count = Arc::new(AtomicU64::new(0));
        let error = Arc::new(Mutex::new(None));
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let handle = {
            let (stop, latest, count, error) = (stop.clone(), latest.clone(), count.clone(), error.clone());
            std::thread::Builder::new().name("stats".into()).spawn(move || {
                let mut stats = match SystemStats::new(gpu_names) {
                    Ok(s) => s,
                    Err(e) => {
                        *error.lock().unwrap() = Some(format!("stats disabled: {e}"));
                        return;
                    }
                };
                let period = (interval * 1e9) as i64;
                let mut next = now_ns() + period;
                loop {
                    // Sleep in short slices so stop is prompt, but sample exactly on schedule.
                    while now_ns() < next {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let left = (next - now_ns()).clamp(0, 100_000_000);
                        std::thread::sleep(Duration::from_nanos(left as u64));
                    }
                    let s = stats.sample(t0);
                    if let Ok(line) = serde_json::to_string(&s) {
                        if let Err(e) = writeln!(file, "{line}").and_then(|_| file.flush()) {
                            *error.lock().unwrap() = Some(format!("stats write failed: {e}"));
                        }
                    }
                    *latest.lock().unwrap() = Some(s);
                    count.fetch_add(1, Ordering::Relaxed);
                    next += period;
                    if next < now_ns() {
                        next = now_ns() + period; // fell behind (system stall): re-anchor, never burst
                    }
                }
            })?
        };
        Ok(Self { stop, handle: Some(handle), latest, count, error })
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn engine_parse_and_aggregate() {
        let items = vec![
            ("pid_1_luid_0x00000000_0x0000FE1B_phys_0_eng_0_engtype_3D".to_string(), 30.0),
            ("pid_2_luid_0x00000000_0x0000FE1B_phys_0_eng_0_engtype_3D".to_string(), 25.0),
            ("pid_2_luid_0x00000000_0x0000FE1B_phys_0_eng_3_engtype_VideoEncode".to_string(), 70.0),
            ("pid_3_luid_0x00000000_0x000177A7_phys_0_eng_0_engtype_3D".to_string(), 80.0),
            ("pid_3_luid_0x00000000_0x000177A7_phys_0_eng_0_engtype_3D".to_string(), 50.0),
        ];
        let agg = aggregate_engines(&items);
        let amd = &agg["0x00000000_0x0000fe1b"];
        assert_eq!(amd.engines["3D"], 55.0);
        assert_eq!(amd.util, 70.0);
        assert_eq!(agg["0x00000000_0x000177a7"].util, 100.0); // capped
        assert_eq!(parse_adapter_luid("luid_0x00000000_0x0000FE1B_phys_0").unwrap(), "0x00000000_0x0000fe1b");
    }
}
