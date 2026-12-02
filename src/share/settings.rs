//! Share settings, saved as JSON in %LOCALAPPDATA%\Afterlight\share.json.
//! The first start copies them from the old AfterlightShare folder, so the
//! room keeps its owner secret (and friends' links keep working).

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// The relay site, e.g. "https://live.example.com".
    pub server: String,
    /// Random secret made on first run, never shown. The relay gives a room to
    /// whoever opens it first and only lets the same owner take it back later
    /// (e.g. after a reconnect), so nobody else can hijack the room name.
    pub owner: String,
    /// Your name: first part of the link and "<name> is live" in link
    /// previews (letters, digits, '.', '-' and '_').
    pub name: String,
    /// Room name in the link (letters, digits, - and _).
    pub room: String,
    /// Room password. It goes in the link, so anyone with the link can watch.
    pub password: String,

    /// Auto quality: resolution, frame rate and bitrate are picked while live
    /// from the viewers' connections (share/auto.rs).
    /// When on, height/fps/bitrate_kbps below are only used for Custom.
    pub auto: bool,
    /// Auto uses at most this share (percent) of what the weakest viewer's
    /// connection carries, leaving the rest for everything else.
    pub auto_pct: u32,

    /// Output height in pixels; 0 = monitor's own resolution.
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// NVENC speed/quality trade-off: 0 = fastest (lowest latency) .. 100 = best quality.
    pub quality: u32,
    /// Seconds between periodic keyframes (0 = only when a viewer needs one).
    pub keyframe_secs: u32,
    pub audio: bool,
    pub audio_kbps: u32,
    /// Apps whose sound is left out of the stream, by exe name ("Discord.exe").
    pub exclude_apps: Vec<String>,

    /// Which monitor to share (0 = primary, then in Windows' order).
    pub monitor: u32,
    pub max_viewers: u32,
    /// UDP port for viewers' traffic; 0 = pick a free one. Set a fixed port
    /// and forward it on your router if some viewers can't connect.
    pub udp_port: u16,
    /// Send a still frame to the relay for link previews (30 s after going
    /// live, then every 5 minutes). Anyone who knows the room name can see it.
    pub link_preview: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            server: DEFAULT_SERVER.into(),
            owner: random_secret(),
            name: default_name(),
            room: random_room(),
            password: random_password(),
            auto: true,
            auto_pct: 80,
            height: 1080,
            fps: 60,
            bitrate_kbps: 8000,
            quality: 0,
            keyframe_secs: 0,
            audio: true,
            audio_kbps: 128,
            exclude_apps: Vec::new(),
            monitor: 0,
            max_viewers: 10,
            udp_port: 0,
            link_preview: true,
        }
    }
}

/// The relay used unless another is set.
pub const DEFAULT_SERVER: &str = "https://afterlight.simpleaob.com";

pub const RESOLUTIONS: &[u32] = &[0, 1440, 1080, 900, 720, 540];

impl Settings {
    fn path() -> std::path::PathBuf {
        crate::brand::app_data_dir().join("share.json")
    }

    /// Where the separate AfterlightShare.exe kept them.
    fn old_path() -> Option<std::path::PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)?;
        Some(base.join("AfterlightShare").join("settings.json"))
    }

    pub fn load() -> Settings {
        let path = Self::path();
        let text = std::fs::read_to_string(&path).ok().or_else(|| Self::old_path().and_then(|p| std::fs::read_to_string(p).ok()));
        let mut s: Settings = text
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        s.sanitize();
        if !path.exists() {
            // First start: keep the new (or copied) secret and room.
            let _ = s.save();
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        let _ = std::fs::create_dir_all(crate::brand::app_data_dir());
        let tmp = Self::path().with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).unwrap())?;
        std::fs::rename(&tmp, Self::path())
    }

    pub fn sanitize(&mut self) {
        self.server = self.server.trim().trim_end_matches('/').to_string();
        if self.server.is_empty() {
            self.server = DEFAULT_SERVER.into();
        } else if !self.server.contains("://") {
            self.server = format!("https://{}", self.server);
        }
        self.name = clean_name(&self.name);
        if self.name.is_empty() {
            self.name = default_name();
        }
        self.room = self.room.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(40).collect();
        if self.room.is_empty() {
            self.room = random_room();
        }
        self.owner = self.owner.chars().filter(|c| c.is_ascii_alphanumeric()).take(64).collect();
        if self.owner.len() < 16 {
            self.owner = random_secret();
        }
        self.password = self.password.chars().filter(|c| c.is_ascii_alphanumeric()).take(64).collect();
        if self.password.len() < 4 {
            self.password = random_password();
        }
        if !RESOLUTIONS.contains(&self.height) {
            self.height = 1080;
        }
        self.fps = if self.fps <= 30 { 30 } else { 60 };
        self.bitrate_kbps = self.bitrate_kbps.clamp(500, 50_000);
        self.quality = self.quality.min(100);
        self.keyframe_secs = self.keyframe_secs.min(30);
        self.audio_kbps = self.audio_kbps.clamp(32, 320);
        self.exclude_apps = clean_apps(&self.exclude_apps);
        self.max_viewers = self.max_viewers.clamp(1, 20);
        self.auto_pct = self.auto_pct.clamp(50, 95);
    }

    /// The link viewers open. The password is after '#', so it is never sent
    /// to (or logged by) the web server; the page reads it locally.
    pub fn share_link(&self) -> String {
        if self.server.is_empty() {
            return String::new();
        }
        format!("{}/{}/{}#{}", self.server, self.name, self.room, self.password)
    }

    /// wss://host/ws for https://host, ws:// for http://.
    pub fn ws_url(&self) -> Option<String> {
        let s = &self.server;
        if let Some(rest) = s.strip_prefix("https://") {
            Some(format!("wss://{rest}/ws"))
        } else if let Some(rest) = s.strip_prefix("http://") {
            Some(format!("ws://{rest}/ws"))
        } else if !s.is_empty() && !s.contains("://") {
            Some(format!("wss://{s}/ws"))
        } else {
            None
        }
    }
}

/// Letters, digits, '.', '-' and '_' only (it's part of the link), at most 32.
pub fn clean_name(s: &str) -> String {
    let s: String = s
        .trim()
        .chars()
        .map(|c| if c == ' ' { '_' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(32)
        .collect();
    s.trim_matches(|c| c == '.' || c == '_' || c == '-').to_string()
}

/// Exe file names, ".exe" added if missing, no duplicates, at most 20.
pub fn clean_apps(apps: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in apps {
        let a = a.trim().rsplit(['\\', '/']).next().unwrap_or("").trim();
        let a: String = a.chars().filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') && !c.is_control()).take(100).collect();
        if a.is_empty() || a.eq_ignore_ascii_case(".exe") {
            continue;
        }
        let a = if a.to_ascii_lowercase().ends_with(".exe") { a } else { format!("{a}.exe") };
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&a)) && out.len() < 20 {
            out.push(a);
        }
    }
    out
}

/// The Windows user name, as a first guess.
fn default_name() -> String {
    let n = clean_name(&std::env::var("USERNAME").unwrap_or_default());
    if n.is_empty() {
        "streamer".into()
    } else {
        n
    }
}

pub fn random_password() -> String {
    random_string(b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789", 12)
}

/// Default room name, so friends sharing one relay don't all land on "live".
pub fn random_room() -> String {
    random_string(b"abcdefghijkmnpqrstuvwxyz23456789", 6)
}

fn random_secret() -> String {
    random_string(b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789", 32)
}

fn random_string(alphabet: &[u8], len: usize) -> String {
    let mut bytes = vec![0u8; len];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| alphabet[*b as usize % alphabet.len()] as char).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_gets_https_and_default() {
        let mut s = Settings { server: "relay.example.com/".into(), ..Default::default() };
        s.sanitize();
        assert_eq!(s.server, "https://relay.example.com");
        s.name = "Simple AOB!".into();
        s.sanitize();
        assert_eq!(s.name, "Simple_AOB");
        assert!(s.share_link().starts_with(&format!("https://relay.example.com/Simple_AOB/{}#", s.room)));
        s.server = "http://lan:8080".into();
        s.sanitize();
        assert_eq!(s.server, "http://lan:8080");
        s.server = "  ".into();
        s.sanitize();
        assert_eq!(s.server, DEFAULT_SERVER);
        assert_eq!(Settings::default().server, DEFAULT_SERVER);
    }

    #[test]
    fn apps_cleaned() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(clean_apps(&v(&[" Discord ", "discord.exe", r"C:\x\Spotify.exe", "", ".exe"])), v(&["Discord.exe", "Spotify.exe"]));
    }
}
