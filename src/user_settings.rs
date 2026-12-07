//! Settings the user can change in the Settings window: volumes, loudness
//! target, the save hotkey and start with Windows. Stored in
//! %LOCALAPPDATA%\Afterlight\settings.json. The Settings window
//! (history process) writes the file and pokes the tray app, which reloads it
//! live: no restart needed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use windows::core::w;
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

/// Posted to the tray window when settings.json changed.
pub const WM_RELOAD_SETTINGS: u32 = WM_APP + 3;
pub const TRAY_CLASS: windows::core::PCWSTR = w!("AfterlightWnd");

/// Win32 MOD_* flags.
pub const MOD_ALT: u32 = 1;
pub const MOD_CONTROL: u32 = 2;
pub const MOD_SHIFT: u32 = 4;
pub const MOD_WIN: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    /// Virtual-key code (0x76 = F7).
    pub vk: u32,
    /// MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN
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
        for (flag, name) in [(MOD_CONTROL, "Ctrl+"), (MOD_ALT, "Alt+"), (MOD_SHIFT, "Shift+"), (MOD_WIN, "Win+")] {
            if self.mods & flag != 0 {
                s.push_str(name);
            }
        }
        s.push_str(&vk_name(self.vk));
        s
    }
}

pub fn vk_name(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk).map(String::from).unwrap_or_default(),
        0x60..=0x69 => format!("Num {}", vk - 0x60),
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x13 => "Pause".into(),
        0x20 => "Space".into(),
        0x21 => "Page Up".into(),
        0x22 => "Page Down".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x91 => "Scroll Lock".into(),
        0xC0 => "`".into(),
        0xBD => "-".into(),
        0xBB => "=".into(),
        _ => format!("Key {vk:#04X}"),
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
fn secs30() -> u32 {
    30
}

pub const MIN_CLIP_SECONDS: u32 = 5;
pub const MAX_CLIP_SECONDS: u32 = 120;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserSettings {
    /// System (game/desktop) audio volume in percent; over 100 boosts.
    #[serde(default = "pct100")]
    pub system_volume: f32,
    /// Microphone volume in percent; over 100 boosts.
    #[serde(default = "pct100")]
    pub mic_volume: f32,
    /// Normalize the saved clip's audio to `target_lufs`.
    #[serde(default = "yes")]
    pub normalize: bool,
    #[serde(default = "minus14")]
    pub target_lufs: f32,
    #[serde(default)]
    pub hotkey: Hotkey,
    /// Length of a saved clip (and of the replay buffer kept in RAM).
    #[serde(default = "secs30")]
    pub clip_seconds: u32,
    /// Exe names left out of the clips' system audio. Separate from Share's list.
    #[serde(default)]
    pub exclude_apps: Vec<String>,
    /// Voice chat (Discord etc., see tracks.rs) volume in percent.
    #[serde(default = "pct100")]
    pub voice_volume: f32,
    /// The mic is part of the clip's main (mixed) track. It always has its own track too.
    #[serde(default = "yes")]
    pub mic_in_mix: bool,
    /// Voice chat is part of the clip's main (mixed) track.
    #[serde(default = "yes")]
    pub voice_in_mix: bool,
    /// Remove background noise from the mic when a clip is saved.
    #[serde(default)]
    pub mic_denoise: bool,
    /// Show the mouse pointer in clips and the live share.
    #[serde(default = "yes")]
    pub capture_cursor: bool,
}

impl Default for UserSettings {
    fn default() -> Self {
        serde_json::from_str("{}").unwrap()
    }
}

pub const MAX_VOLUME: f32 = 400.0;

fn path() -> PathBuf {
    crate::log::app_data_dir().join("settings.json")
}

impl UserSettings {
    pub fn load() -> Self {
        let mut s: UserSettings = std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        s.system_volume = s.system_volume.clamp(0.0, MAX_VOLUME);
        s.mic_volume = s.mic_volume.clamp(0.0, MAX_VOLUME);
        s.voice_volume = s.voice_volume.clamp(0.0, MAX_VOLUME);
        s.target_lufs = s.target_lufs.clamp(-30.0, -6.0);
        s.clip_seconds = s.clip_seconds.clamp(MIN_CLIP_SECONDS, MAX_CLIP_SECONDS);
        s.exclude_apps = crate::share::settings::clean_apps(&s.exclude_apps);
        s
    }

}

// ---- live values used by the recorder ----

static CURRENT: RwLock<Option<UserSettings>> = RwLock::new(None);
static GAIN_SYS: AtomicU32 = AtomicU32::new(0x3f80_0000); // 1.0f32
static GAIN_MIC: AtomicU32 = AtomicU32::new(0x3f80_0000);
static GAIN_VOICE: AtomicU32 = AtomicU32::new(0x3f80_0000);
static CLIP_SECS: AtomicU32 = AtomicU32::new(30);
static CURSOR: AtomicBool = AtomicBool::new(true);

/// Make `s` the live settings (volumes take effect on the next audio packet).
pub fn apply(s: UserSettings) {
    GAIN_SYS.store((s.system_volume / 100.0).to_bits(), Ordering::Relaxed);
    GAIN_MIC.store((s.mic_volume / 100.0).to_bits(), Ordering::Relaxed);
    GAIN_VOICE.store((s.voice_volume / 100.0).to_bits(), Ordering::Relaxed);
    CLIP_SECS.store(s.clip_seconds.clamp(MIN_CLIP_SECONDS, MAX_CLIP_SECONDS), Ordering::Relaxed);
    CURSOR.store(s.capture_cursor, Ordering::Relaxed);
    *CURRENT.write().unwrap() = Some(s);
}

pub fn current() -> UserSettings {
    CURRENT.read().unwrap().clone().unwrap_or_default()
}

/// Seconds per saved clip. A longer setting fills up from the moment it's
/// changed; a shorter one trims the buffer on the next frame.
pub fn clip_seconds() -> i64 {
    CLIP_SECS.load(Ordering::Relaxed) as i64
}

/// Capture the mouse pointer (recorder and screen share; applies live).
pub fn capture_cursor() -> bool {
    CURSOR.load(Ordering::Relaxed)
}

/// Linear gain for an audio source.
pub fn gain(src: crate::replay::Src) -> f32 {
    use crate::replay::Src;
    let a = match src {
        Src::System => &GAIN_SYS,
        Src::Mic => &GAIN_MIC,
        Src::Voice => &GAIN_VOICE,
    };
    f32::from_bits(a.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_labels() {
        assert_eq!(Hotkey::default().label(), "F7");
        assert_eq!(Hotkey { vk: 0x53, mods: MOD_CONTROL | MOD_SHIFT }.label(), "Ctrl+Shift+S");
        assert_eq!(Hotkey { vk: 0x60, mods: MOD_ALT }.label(), "Alt+Num 0");
    }

    #[test]
    fn old_files_get_defaults() {
        let s: UserSettings = serde_json::from_str("{\"mic_volume\": 150}").unwrap();
        assert_eq!(s.mic_volume, 150.0);
        assert_eq!(s.system_volume, 100.0);
        assert!(s.normalize);
        assert_eq!(s.hotkey, Hotkey::default());
        assert_eq!(s.clip_seconds, 30);
        assert!(s.exclude_apps.is_empty());
        assert_eq!(s.voice_volume, 100.0);
        assert!(s.mic_in_mix && s.voice_in_mix && !s.mic_denoise);
        assert!(s.capture_cursor);
    }
}
