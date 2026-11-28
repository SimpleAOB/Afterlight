//! The app's name, where its files live, and a one-time move from the old
//! "Screen Clips Recorder" names to "Afterlight".
//!
//! Shared by the recorder and the UI crate (ui/ includes this file by path).
//! Both call `migrate()` first thing, before anything creates the new folders,
//! so whichever starts first after the rename does the move:
//!
//!   %LOCALAPPDATA%\ScreenClipsRecorder        -> %LOCALAPPDATA%\Afterlight
//!   %USERPROFILE%\Videos\ScreenClips          -> %USERPROFILE%\Videos\Afterlight
//!   %LOCALAPPDATA%\com.screenclipsrecorder.ui -> %LOCALAPPDATA%\com.afterlight.ui (WebView data)
//!   HKCU\...\Run "ScreenClipsRecorder"        -> "Afterlight" (start with Windows)
//!
//! Folders are renamed, never deleted. If a rename fails (a file held open),
//! app data is copied instead and the old folder is left as it was, and the
//! clips folder keeps being read from its old place until a later start can
//! move it.

use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "Afterlight";

const OLD_DATA_DIR: &str = "ScreenClipsRecorder";
const OLD_CLIPS_DIR: &str = "ScreenClips";
const OLD_WEBVIEW_DIR: &str = "com.screenclipsrecorder.ui";
const NEW_WEBVIEW_DIR: &str = "com.afterlight.ui";

/// Name of the HKCU\...\Run value for "Start with Windows".
pub const RUN_VALUE: &str = "Afterlight";
const OLD_RUN_VALUE: &str = "ScreenClipsRecorder";

fn local_app_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

fn videos() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("Videos")
}

/// %LOCALAPPDATA%\Afterlight (settings.json, clips.json, history.json, thumbs\, posters\, log.txt)
pub fn app_data_dir() -> PathBuf {
    local_app_data().join(APP_NAME)
}

/// %USERPROFILE%\Videos\Afterlight, or the old Videos\ScreenClips while that
/// one couldn't be moved yet.
pub fn clips_dir() -> PathBuf {
    let new = videos().join(APP_NAME);
    let old = videos().join(OLD_CLIPS_DIR);
    if !new.exists() && old.is_dir() {
        return old;
    }
    new
}

/// Moves the old folders to their new names. Returns what happened, for the
/// log (the logger isn't up yet when this runs).
pub fn migrate() -> Vec<String> {
    let mut notes = Vec::new();
    move_dir(&local_app_data().join(OLD_DATA_DIR), &app_data_dir(), true, &mut notes);
    move_dir(&videos().join(OLD_CLIPS_DIR), &videos().join(APP_NAME), false, &mut notes);
    move_dir(&local_app_data().join(OLD_WEBVIEW_DIR), &local_app_data().join(NEW_WEBVIEW_DIR), false, &mut notes);
    notes
}

fn move_dir(old: &Path, new: &Path, copy_if_stuck: bool, notes: &mut Vec<String>) {
    if !old.is_dir() || new.exists() {
        return;
    }
    match std::fs::rename(old, new) {
        Ok(()) => notes.push(format!("Moved {} to {}", old.display(), new.display())),
        Err(e) if copy_if_stuck => match copy_dir(old, new) {
            Ok(()) => notes.push(format!("Couldn't move {} ({e}); copied it to {} instead", old.display(), new.display())),
            Err(e2) => notes.push(format!("Couldn't move {} ({e}) or copy it ({e2})", old.display())),
        },
        Err(e) => notes.push(format!("Couldn't move {} to {} yet: {e}", old.display(), new.display())),
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dst = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dst)?;
        } else {
            std::fs::copy(entry.path(), &dst)?;
        }
    }
    Ok(())
}

/// If "Start with Windows" was on under the old name, turn it on under the
/// new one, pointing at `exe` (Afterlight.exe), and remove the old value.
pub fn migrate_autostart(exe: &Path) -> Option<String> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::*;
    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    unsafe {
        let mut size = 0u32;
        let had_old = RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), &HSTRING::from(OLD_RUN_VALUE), RRF_RT_REG_SZ, None, None, Some(&mut size)).is_ok();
        if !had_old || !exe.exists() {
            return None;
        }
        let mut key = HKEY::default();
        RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None).ok().ok()?;
        let cmd = format!("\"{}\"", exe.display());
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
        let set = RegSetValueExW(key, &HSTRING::from(RUN_VALUE), None, REG_SZ, Some(bytes)).ok();
        if set.is_ok() {
            let _ = RegDeleteValueW(key, &HSTRING::from(OLD_RUN_VALUE));
        }
        let _ = RegCloseKey(key);
        Some(match set {
            Ok(()) => format!("Start with Windows now runs {cmd}"),
            Err(e) => format!("Couldn't move the Start with Windows entry: {e}"),
        })
    }
}
