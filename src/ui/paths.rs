//! Where things live. Same places the recorder uses.

use std::path::PathBuf;

use windows::core::HSTRING;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

/// %LOCALAPPDATA%\Afterlight (settings.json, history.json, thumbs\, posters\, log.txt)
pub fn app_data_dir() -> PathBuf {
    crate::brand::app_data_dir()
}

/// %USERPROFILE%\Videos\Afterlight
pub fn clips_dir() -> PathBuf {
    crate::brand::clips_dir()
}

pub fn thumbs_dir() -> PathBuf {
    app_data_dir().join("thumbs")
}

/// ".t2": frame from near the end of the clip. Bumping it remakes every thumbnail.
pub fn thumb_path(stem: &str) -> PathBuf {
    thumbs_dir().join(format!("{stem}.t2.jpg"))
}

/// Older thumbnail (frame from the start), removed once it's replaced.
pub fn old_thumb_path(stem: &str) -> PathBuf {
    thumbs_dir().join(format!("{stem}.jpg"))
}

/// Afterlight.exe: the window runs from the same exe.
pub fn recorder_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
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
