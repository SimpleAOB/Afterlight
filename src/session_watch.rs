//! When a fullscreen app (usually a game) you saved clips in closes, open the
//! window on the clips from that session, so they aren't forgotten.
//!
//! A session is one run of one process. The first clip saved while a
//! fullscreen window of that process was in front starts it; every clip from
//! it gets the session id in clips.json ("session"). We only hold a handle to
//! the process and wait for it to end: no injection and nothing read from it,
//! so anti-cheat has nothing to object to.
//!
//! On/off: "clips_after_game" in settings.json (default on).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, WaitForSingleObject, INFINITE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

use crate::game_tag::Foreground;

/// pid -> session id, for processes we are waiting on.
static SESSIONS: Mutex<Option<HashMap<u32, String>>> = Mutex::new(None);
/// Clips being written that belong to a session (the window waits for them).
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Held while a session's clip is being saved.
pub struct Tag {
    pub id: String,
}

impl Drop for Tag {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

fn enabled() -> bool {
    let path = crate::log::app_data_dir().join("settings.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("clips_after_game").and_then(|b| b.as_bool()))
        .unwrap_or(true)
}

/// F7 was pressed with `fg` in front. If it's a fullscreen app, returns the
/// session this clip belongs to (starting one and watching the process if new).
pub fn on_save(fg: &Foreground) -> Option<Tag> {
    if !fg.fullscreen || fg.pid == 0 || fg.pid == std::process::id() {
        return None;
    }
    let exe = fg.exe_path.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if exe.eq_ignore_ascii_case("explorer.exe") {
        return None;
    }
    let mut guard = SESSIONS.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    let id = match map.get(&fg.pid) {
        Some(id) => id.clone(),
        None => {
            let proc = Proc::open(fg.pid)?;
            let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            let id = format!("{}-{ms}", fg.pid);
            map.insert(fg.pid, id.clone());
            log!("Session {id} started ({exe})");
            let (pid, id2) = (fg.pid, id.clone());
            let spawned = std::thread::Builder::new().name("session-watch".into()).spawn(move || {
                proc.wait();
                drop(proc);
                if let Some(m) = SESSIONS.lock().unwrap().as_mut() {
                    m.remove(&pid);
                }
                log!("Session {id2} ended ({exe})");
                on_end(&id2);
            });
            if spawned.is_err() {
                map.remove(&fg.pid);
                return None;
            }
            id
        }
    };
    IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
    Some(Tag { id })
}

/// The process is gone: once its clips are written, open the window on them.
fn on_end(id: &str) {
    // Let a save that was running when the game closed finish.
    std::thread::sleep(Duration::from_millis(1500));
    let t0 = Instant::now();
    while IN_FLIGHT.load(Ordering::Acquire) > 0 && t0.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(250));
    }
    if !enabled() {
        return;
    }
    let n = clips_in(id);
    if n == 0 {
        return;
    }
    // Another game (or a fullscreen video) is in front now: don't pop up over it.
    while crate::game_tag::fullscreen_foreground() {
        std::thread::sleep(Duration::from_secs(3));
    }
    log!("Showing {n} clip(s) from session {id}");
    crate::open_session(id);
}

/// How many clips of this session are still on disk.
fn clips_in(id: &str) -> usize {
    let dir = crate::clip_writer::clips_dir();
    crate::sidecar::Store::load()
        .clips
        .iter()
        .filter(|(name, m)| m.extra.get("session").and_then(|v| v.as_str()) == Some(id) && dir.join(name).exists())
        .count()
}

/// A process handle that can tell when the process ends.
struct Proc {
    h: HANDLE,
    /// Opened with SYNCHRONIZE (can wait on it); otherwise poll the exit code.
    sync: bool,
}

unsafe impl Send for Proc {}

impl Proc {
    fn open(pid: u32) -> Option<Proc> {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                return Some(Proc { h, sync: true });
            }
            // Some anti-cheat drivers strip SYNCHRONIZE from handles to their game.
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok().map(|h| Proc { h, sync: false })
        }
    }

    fn wait(&self) {
        unsafe {
            if self.sync && WaitForSingleObject(self.h, INFINITE) == WAIT_OBJECT_0 {
                return;
            }
            loop {
                let mut code = 0u32;
                if GetExitCodeProcess(self.h, &mut code).is_err() || code != STILL_ACTIVE.0 as u32 {
                    return;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.h);
        }
    }
}
