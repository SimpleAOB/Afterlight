//! Tiny append-only file logger: %LOCALAPPDATA%\ScreenShare\log.txt
//! (the temp folder elsewhere). Release builds have no console.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG: OnceLock<Mutex<File>> = OnceLock::new();

/// Everything this app stores lives here, separate from the recorder's
/// folder, so deleting the screen share leaves nothing of the recorder behind.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("ScreenShare")
}

pub fn init() {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("log.txt");
    if std::fs::metadata(&path).map(|m| m.len() > 5 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = LOG.set(Mutex::new(f));
    }
}

pub fn write(msg: &str) {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let secs = (ms / 1000) % 86400;
    let line = format!(
        "{:02}:{:02}:{:02}.{:03} UTC [{}] {}\n",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60,
        ms % 1000,
        std::thread::current().name().unwrap_or("?"),
        msg
    );
    if let Some(f) = LOG.get() {
        if let Ok(mut f) = f.lock() {
            let _ = f.write_all(line.as_bytes());
        }
    }
    if cfg!(debug_assertions) || cfg!(not(windows)) {
        eprint!("{line}");
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(&format!($($arg)*)) };
}
