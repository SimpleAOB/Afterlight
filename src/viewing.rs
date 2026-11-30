//! Which clips the window is showing right now, so the tray app's AV1 shrink
//! doesn't swap a file out from under the player.
//!
//! The window (its own process) writes viewing.json in app data whenever its
//! player or trim view opens or closes a clip. The shrink worker checks it
//! before replacing a clip and waits while the clip is open. The file names
//! the window's process (id and start time, since ids are reused after a
//! restart), so a window that crashed, was killed or went down with the PC
//! never holds a clip back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default)]
struct Viewing {
    pid: u32,
    #[serde(default)]
    started: u64,
    clips: Vec<PathBuf>,
}

fn file() -> PathBuf {
    crate::brand::app_data_dir().join("viewing.json")
}

/// Window side: slot ("player", "crop") -> the clip it shows.
static SLOTS: Mutex<BTreeMap<String, PathBuf>> = Mutex::new(BTreeMap::new());

/// Window side: `slot` now shows `clip`, or nothing.
pub fn set(slot: &str, clip: Option<PathBuf>) {
    let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    match clip {
        Some(c) => slots.insert(slot.to_string(), c),
        None => slots.remove(slot),
    };
    let pid = std::process::id();
    let v = Viewing { pid, started: start_time(pid).unwrap_or(0), clips: slots.values().cloned().collect() };
    let path = file();
    let tmp = path.with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string(&v) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Tray side: is `clip` open in the window?
pub fn is_open(clip: &Path) -> bool {
    let Some(v) = std::fs::read_to_string(file()).ok().and_then(|t| serde_json::from_str::<Viewing>(&t).ok()) else {
        return false;
    };
    let want = clip.to_string_lossy().to_lowercase();
    v.clips.iter().any(|c| c.to_string_lossy().to_lowercase() == want) && alive(v.pid, v.started)
}

/// The window process is still running: same id and same start time.
fn alive(pid: u32, started: u64) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    if pid == 0 || started == 0 || start_time(pid) != Some(started) {
        return false;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(h);
        ok
    }
}

/// When the process started (FILETIME ticks).
fn start_time(pid: u32) -> Option<u64> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        ok.then(|| ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
    }
}
