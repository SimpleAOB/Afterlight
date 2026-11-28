//! Tiny append-only file logger. The app has no console in release builds,
//! so everything worth knowing goes to %LOCALAPPDATA%\ScreenClipsRecorder\log.txt.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static LOG: OnceLock<Mutex<File>> = OnceLock::new();

pub fn app_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("ScreenClipsRecorder")
}

pub fn init() {
    let dir = app_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("log.txt");
    // Keep the log from growing forever: start fresh when it passes 5 MB.
    if std::fs::metadata(&path).map(|m| m.len() > 5 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = LOG.set(Mutex::new(f));
    }
}

pub fn write(msg: &str) {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{:?}] {}\n",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds,
        std::thread::current().name().unwrap_or("?"),
        msg
    );
    if let Some(f) = LOG.get() {
        if let Ok(mut f) = f.lock() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
    }
    #[cfg(debug_assertions)]
    eprint!("{line}");
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(&format!($($arg)*)) };
}
