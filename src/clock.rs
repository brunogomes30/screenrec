//! Session clock: QueryPerformanceCounter in nanoseconds.
//!
//! QPC is system-wide and is also the time base of Windows.Graphics.Capture's
//! `SystemRelativeTime`, so frame timestamps and input timestamps share one clock.

use std::sync::OnceLock;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

static FREQ: OnceLock<i64> = OnceLock::new();

fn freq() -> i64 {
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { QueryPerformanceFrequency(&mut f).expect("QueryPerformanceFrequency") };
        f
    })
}

/// Current QPC time in nanoseconds.
#[inline]
pub fn now_ns() -> i64 {
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    let f = freq();
    // Split to avoid overflow without i128 in the hot path.
    (c / f) * 1_000_000_000 + (c % f) * 1_000_000_000 / f
}

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// RFC 3339 UTC timestamp, e.g. 2026-12-15T16:12:03.123Z.
pub fn utc_iso(unix_ms: u64) -> String {
    let secs = (unix_ms / 1000) as i64;
    let ms = unix_ms % 1000;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z",
        sod / 3600,
        (sod / 60) % 60,
        sod % 60
    )
}

/// Session folder name in local time: `YYYY-MM-DD_HH-mm-SS`.
/// (Windows forbids `:` in file names, so the time uses `-`.)
pub fn folder_stamp_local() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format_stamp(st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond)
}

pub fn format_stamp(y: u16, mo: u16, d: u16, h: u16, mi: u16, s: u16) -> String {
    format!("{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}")
}

// Howard Hinnant's days -> civil date algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn iso() {
        assert_eq!(utc_iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_iso(1_765_814_400_123), "2025-12-15T16:00:00.123Z");
        assert_eq!(format_stamp(2026, 12, 15, 9, 5, 7), "2026-12-15_09-05-07");
        assert_eq!(folder_stamp_local().len(), 19);
    }
    #[test]
    fn monotonic() {
        let a = now_ns();
        let b = now_ns();
        assert!(b >= a);
    }
}
