//! Tiny append-only file logger: %LOCALAPPDATA%\AfterlightShare\log.txt
//! (the temp folder elsewhere). Release builds have no console.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG: OnceLock<Mutex<File>> = OnceLock::new();

fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// Everything this app stores lives here, separate from the recorder's
/// folder, so deleting Afterlight Share leaves nothing of the recorder behind.
pub fn data_dir() -> PathBuf {
    local_app_data().join("AfterlightShare")
}

/// One-time move from the old "ScreenShare" names: the settings/log folder and
/// Tauri's WebView folder (named after the app identifier). Renamed, never
/// deleted; if the settings folder can't be renamed, settings.json is copied.
fn migrate() -> Vec<String> {
    let base = local_app_data();
    let mut notes = Vec::new();
    for (old, new) in [("ScreenShare", "AfterlightShare"), ("com.screenclipsrecorder.screenshare", "com.afterlight.share")] {
        let (old, new) = (base.join(old), base.join(new));
        if !old.is_dir() || new.exists() {
            continue;
        }
        notes.push(match std::fs::rename(&old, &new) {
            Ok(()) => format!("Moved {} to {}", old.display(), new.display()),
            Err(e) if old.join("settings.json").is_file() => {
                let copied = std::fs::create_dir_all(&new).and_then(|_| std::fs::copy(old.join("settings.json"), new.join("settings.json")));
                format!("Couldn't move {} ({e}); copied settings.json: {}", old.display(), copied.is_ok())
            }
            Err(e) => format!("Couldn't move {} to {}: {e}", old.display(), new.display()),
        });
    }
    notes
}

pub fn init() {
    let moved = migrate();
    init_file();
    for note in moved {
        write(&note);
    }
}

fn init_file() {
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
