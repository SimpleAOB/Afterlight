//! settings.json, shared with the recorder. This window writes it and pokes
//! the tray app, which reloads it live. Keys this window doesn't know are kept.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetSystemMetrics, PostMessageW, SM_CXSCREEN, SM_CYSCREEN, WM_APP};

use crate::ui::paths;

/// Posted to the tray window when settings.json changed (same as the recorder's user_settings.rs).
const WM_RELOAD_SETTINGS: u32 = WM_APP + 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    /// Virtual-key code (0x76 = F7).
    pub vk: u32,
    /// MOD_ALT 1 | MOD_CONTROL 2 | MOD_SHIFT 4 | MOD_WIN 8
    #[serde(default)]
    pub mods: u32,
}

impl Default for Hotkey {
    fn default() -> Self {
        Hotkey { vk: 0x76, mods: 0 }
    }
}

impl Hotkey {
    pub fn label(&self) -> String {
        let mut s = String::new();
        for (flag, name) in [(2, "Ctrl+"), (1, "Alt+"), (4, "Shift+"), (8, "Win+")] {
            if self.mods & flag != 0 {
                s.push_str(name);
            }
        }
        s.push_str(&match self.vk {
            0x70..=0x87 => format!("F{}", self.vk - 0x6F),
            0x30..=0x39 | 0x41..=0x5A => char::from_u32(self.vk).map(String::from).unwrap_or_default(),
            0x60..=0x69 => format!("Num {}", self.vk - 0x60),
            vk => format!("Key {vk:#04X}"),
        });
        s
    }
}

fn pct100() -> f32 {
    100.0
}
fn yes() -> bool {
    true
}
fn minus14() -> f32 {
    -14.0
}
fn thirty() -> u32 {
    30
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UserSettings {
    #[serde(default = "pct100")]
    pub system_volume: f32,
    #[serde(default = "pct100")]
    pub mic_volume: f32,
    #[serde(default = "yes")]
    pub normalize: bool,
    #[serde(default = "minus14")]
    pub target_lufs: f32,
    #[serde(default)]
    pub hotkey: Hotkey,
    /// Replay length in seconds, 5 to 120.
    #[serde(default = "thirty")]
    pub clip_seconds: u32,
    /// Re-encode saved clips to AV1 on the GPU in the background (the recorder's shrink.rs).
    #[serde(default = "yes")]
    pub shrink_av1: bool,
    /// Same, on the CPU, for GPUs without a hardware AV1 encoder (much slower, so off unless chosen).
    #[serde(default)]
    pub shrink_av1_cpu: bool,
    /// Open the window on a game's clips when it closes (the recorder's session_watch.rs).
    #[serde(default = "yes")]
    pub clips_after_game: bool,
    /// Delete the oldest clips past this many GB (favorites are kept). 0 = no limit.
    #[serde(default)]
    pub storage_limit_gb: f64,
    /// Apps left out of the clips' system audio (the recorder's audio.rs). Not Share's list.
    #[serde(default)]
    pub exclude_apps: Vec<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for UserSettings {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

fn path() -> PathBuf {
    paths::app_data_dir().join("settings.json")
}

impl UserSettings {
    pub fn load() -> Self {
        let mut s: UserSettings = std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        s.clamp();
        s
    }

    pub fn clamp(&mut self) {
        self.system_volume = self.system_volume.clamp(0.0, 400.0);
        self.mic_volume = self.mic_volume.clamp(0.0, 400.0);
        self.target_lufs = self.target_lufs.clamp(-30.0, -6.0);
        self.clip_seconds = self.clip_seconds.clamp(5, 120);
        self.exclude_apps = crate::share::settings::clean_apps(&self.exclude_apps);
        self.storage_limit_gb = if self.storage_limit_gb.is_finite() && self.storage_limit_gb >= 1.0 { self.storage_limit_gb.min(100_000.0) } else { 0.0 };
    }

    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(paths::app_data_dir())?;
        let t = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        // Write then rename, so the recorder never reads half a file.
        let tmp = path().with_extension("json.tmp");
        std::fs::write(&tmp, t)?;
        std::fs::rename(&tmp, path())
    }
}

/// Is the tray app running?
pub fn recorder_running() -> bool {
    unsafe { FindWindowW(w!("AfterlightWnd"), None).is_ok_and(|h| !h.0.is_null()) }
}

/// Tell the running tray app to reload settings.json. Returns false if it isn't running.
pub fn notify_recorder() -> bool {
    unsafe {
        match FindWindowW(w!("AfterlightWnd"), None) {
            Ok(h) if !h.0.is_null() => PostMessageW(Some(h), WM_RELOAD_SETTINGS, WPARAM(0), LPARAM(0)).is_ok(),
            _ => false,
        }
    }
}

/// Rough RAM the replay buffer takes per second at this screen's size: the
/// recorder's bitrate rule (0.12 bits per pixel at 60 fps, 8 to 60 Mbps) plus
/// the float PCM kept for loudness normalization.
pub fn buffer_mb_per_sec() -> f64 {
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let bits = (w.max(1) as f64 * h.max(1) as f64 * 60.0 * 0.12).clamp(8e6, 60e6);
    // Video, plus game, mic and voice chat kept as 16-bit stereo PCM.
    bits / 8.0 / 1_048_576.0 + 3.0 * 48_000.0 * 2.0 * 2.0 / 1_048_576.0
}

// ---- start with Windows (HKCU\...\Run), same value the recorder uses ----

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = crate::brand::RUN_VALUE;

pub fn autostart_enabled() -> bool {
    unsafe {
        let mut size = 0u32;
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), &HSTRING::from(RUN_VALUE), RRF_RT_REG_SZ, None, None, Some(&mut size)).is_ok()
    }
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None)
            .ok()
            .map_err(|e| e.to_string())?;
        let r = if on {
            let exe = paths::recorder_exe();
            if !exe.exists() {
                let _ = RegCloseKey(key);
                return Err(format!("{} not found", exe.display()));
            }
            let cmd = format!("\"{}\"", exe.display());
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(key, &HSTRING::from(RUN_VALUE), None, REG_SZ, Some(bytes)).ok()
        } else {
            let r = RegDeleteValueW(key, &HSTRING::from(RUN_VALUE));
            if r == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND { Ok(()) } else { r.ok() }
        };
        let _ = RegCloseKey(key);
        r.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_unknown_keys_and_defaults() {
        let s: UserSettings = serde_json::from_str(r#"{"mic_volume":150,"future_thing":7}"#).unwrap();
        assert_eq!(s.mic_volume, 150.0);
        assert_eq!(s.system_volume, 100.0);
        assert_eq!(s.clip_seconds, 30);
        assert!(s.normalize);
        assert!(serde_json::to_string(&s).unwrap().contains("future_thing"));
        assert_eq!(Hotkey { vk: 0x53, mods: 2 | 4 }.label(), "Ctrl+Shift+S");
    }
}
