//! Works out which game a clip came from: the app that owns the foreground
//! window when F7 is pressed. This only asks Windows about the window and its
//! process (no injection, no reading game memory), so it is anti-cheat safe.

use std::path::{Path, PathBuf};

use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId};

/// What we grab on the hotkey thread: just a few cheap calls.
#[derive(Clone, Debug, Default)]
pub struct Foreground {
    pub exe_path: Option<PathBuf>,
    pub title: String,
    pub pid: u32,
    /// The window covers its whole monitor (exclusive or borderless fullscreen).
    pub fullscreen: bool,
}

#[derive(Clone, Debug, Default)]
pub struct GameInfo {
    pub name: String,
    pub exe: String,
    pub steam_appid: Option<u32>,
}

pub fn capture_foreground() -> Foreground {
    unsafe {
        let hwnd: HWND = GetForegroundWindow();
        if hwnd.0.is_null() {
            return Foreground::default();
        }
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut exe_path = None;
        if pid != 0 {
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut path = [0u16; 1024];
                let mut len = path.len() as u32;
                if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len).is_ok() {
                    exe_path = Some(PathBuf::from(String::from_utf16_lossy(&path[..len as usize])));
                }
                let _ = CloseHandle(h);
            }
        }
        Foreground { exe_path, title, pid, fullscreen: is_fullscreen(hwnd) }
    }
}

/// Does this window cover its whole monitor? The desktop and taskbar don't count.
pub fn is_fullscreen(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.0.is_null() {
            return false;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        if ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"].contains(&class.as_str()) {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
        if mon.is_invalid() {
            return false;
        }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

/// The foreground window, if it is fullscreen and not the desktop.
pub fn fullscreen_foreground() -> bool {
    unsafe { is_fullscreen(GetForegroundWindow()) }
}

/// Turn the foreground app into a friendly game name. Order: the Steam
/// library's name for it, the exe's "File description", the window title,
/// then the exe name.
pub fn resolve(fg: &Foreground) -> GameInfo {
    let Some(path) = fg.exe_path.as_deref() else {
        return GameInfo { name: clean_title(&fg.title).unwrap_or_else(|| "Unknown".into()), ..Default::default() };
    };
    let exe = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if exe.eq_ignore_ascii_case("explorer.exe") {
        return GameInfo { name: "Desktop".into(), exe, steam_appid: None };
    }
    if let Some((name, appid)) = steam_lookup(path) {
        return GameInfo { name, exe, steam_appid: Some(appid) };
    }
    let name = file_description(path)
        .filter(|d| !is_generic(d, &stem))
        .or_else(|| clean_title(&fg.title))
        .unwrap_or(stem);
    GameInfo { name, exe, steam_appid: None }
}

fn is_generic(desc: &str, stem: &str) -> bool {
    let d = desc.trim();
    let lower = d.to_ascii_lowercase();
    d.is_empty()
        || d.eq_ignore_ascii_case(stem)
        || ["shipping", "unreal", "win64", "launcher", "bootstrap", "unity", "game.exe"].iter().any(|w| lower.contains(w))
        || lower == "game"
}

fn clean_title(t: &str) -> Option<String> {
    // "Rocket League (64-bit, DX11, Cooked)" -> "Rocket League"
    let t = t.split(" (").next().unwrap_or(t).trim();
    (!t.is_empty() && t.chars().count() <= 60).then(|| t.to_string())
}

fn file_description(path: &Path) -> Option<String> {
    unsafe {
        let p = HSTRING::from(path.as_os_str());
        let size = GetFileVersionInfoSizeW(&p, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&p, None, size, data.as_mut_ptr() as *mut _).ok()?;
        // First language/codepage pair.
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        let lang = if VerQueryValueW(data.as_ptr() as *const _, &HSTRING::from("\\VarFileInfo\\Translation"), &mut ptr, &mut len).as_bool() && len >= 4 {
            let pair = std::slice::from_raw_parts(ptr as *const u16, 2);
            format!("{:04x}{:04x}", pair[0], pair[1])
        } else {
            "040904b0".to_string()
        };
        let key = HSTRING::from(format!("\\StringFileInfo\\{lang}\\FileDescription"));
        if VerQueryValueW(data.as_ptr() as *const _, &key, &mut ptr, &mut len).as_bool() && len > 1 {
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr as *const u16, len as usize - 1));
            let s = s.trim_end_matches('\0').trim().to_string();
            return (!s.is_empty()).then_some(s);
        }
        None
    }
}

/// If the exe lives in <library>\steamapps\common\<dir>\..., find the
/// appmanifest whose installdir is <dir> and return its name and app id.
pub fn steam_lookup(exe: &Path) -> Option<(String, u32)> {
    let parts: Vec<_> = exe.components().collect();
    let i = parts.iter().position(|c| c.as_os_str().eq_ignore_ascii_case("steamapps"))?;
    if !parts.get(i + 1)?.as_os_str().eq_ignore_ascii_case("common") {
        return None;
    }
    let dir = parts.get(i + 2)?.as_os_str().to_string_lossy().into_owned();
    let steamapps: PathBuf = parts[..=i].iter().collect();
    for entry in std::fs::read_dir(&steamapps).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !(name.starts_with("appmanifest_") && name.ends_with(".acf")) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        let kv = acf_values(&text);
        let get = |k: &str| kv.iter().find(|(key, _)| key.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
        if get("installdir").is_some_and(|d| d.eq_ignore_ascii_case(&dir)) {
            let appid = get("appid")?.parse().ok()?;
            return Some((get("name").unwrap_or(dir), appid));
        }
    }
    None
}

/// Top-level "key" "value" pairs from a Valve KeyValues (.acf) file.
fn acf_values(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let q: Vec<&str> = l.split('"').collect();
            // ["\t", key, "\t\t", value, ""]
            (q.len() >= 5).then(|| (q[1].to_string(), q[3].to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_acf() {
        let t = "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike 2\"\n\t\"installdir\"\t\t\"Counter-Strike Global Offensive\"\n}";
        let kv = acf_values(t);
        assert!(kv.contains(&("appid".into(), "730".into())));
        assert!(kv.contains(&("installdir".into(), "Counter-Strike Global Offensive".into())));
    }

    #[test]
    fn cleans_titles() {
        assert_eq!(clean_title("Rocket League (64-bit, DX11, Cooked)").as_deref(), Some("Rocket League"));
        assert_eq!(clean_title("  "), None);
    }
}
