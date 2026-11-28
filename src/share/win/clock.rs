//! One monotonic clock for every stream, in 100 ns units (the unit Media
//! Foundation and WASAPI already use). Video frames and audio packets are both
//! stamped from QueryPerformanceCounter, so they stay in sync over long sessions.

use std::sync::OnceLock;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

static FREQ: OnceLock<i64> = OnceLock::new();

fn freq() -> i64 {
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { let _ = QueryPerformanceFrequency(&mut f); }
        f.max(1)
    })
}

/// Current time in 100 ns units.
pub fn now_hns() -> i64 {
    let mut c = 0i64;
    unsafe { let _ = QueryPerformanceCounter(&mut c); }
    let f = freq();
    (c / f) * 10_000_000 + (c % f) * 10_000_000 / f
}

pub const HNS_PER_SEC: i64 = 10_000_000;
