//! Where things live. Same places the recorder uses.

use std::path::PathBuf;

use windows::core::HSTRING;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

/// %LOCALAPPDATA%\ScreenClipsRecorder (settings.json, history.json, thumbs\, posters\, log.txt)
pub fn app_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("ScreenClipsRecorder")
}

/// %USERPROFILE%\Videos\ScreenClips
pub fn clips_dir() -> PathBuf {
    let base = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Videos").join("ScreenClips")
}

pub fn thumbs_dir() -> PathBuf {
    app_data_dir().join("thumbs")
}

/// Same name the old egui window used, so its cached thumbnails are reused.
pub fn thumb_path(stem: &str) -> PathBuf {
    thumbs_dir().join(format!("{stem}.jpg"))
}

/// The recorder exe sits next to this one (both build into target\release).
pub fn recorder_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default().with_file_name("ScreenClipsRecorder.exe")
}

pub fn steam_dir() -> Option<PathBuf> {
    unsafe {
        let mut buf = [0u16; 512];
        let mut size = (buf.len() * 2) as u32;
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from("Software\\Valve\\Steam"),
            &HSTRING::from("SteamPath"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        let s = String::from_utf16_lossy(&buf[..n]);
        (!s.is_empty()).then(|| PathBuf::from(s))
    }
}

/// Appends a line to the shared log.txt (the recorder writes there too).
pub fn log(msg: &str) {
    use std::io::Write;
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [ui] {}\n",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds, msg
    );
    let _ = std::fs::create_dir_all(app_data_dir());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(app_data_dir().join("log.txt")) {
        let _ = f.write_all(line.as_bytes());
    }
}
