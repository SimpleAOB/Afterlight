//! Discord status: "Playing Afterlight" on the user's Discord profile, through
//! the Discord app's local pipe (\\.\pipe\discord-ipc-N). Nothing goes over
//! the network from here, and no game is touched: the game name comes from
//! the foreground window, same as clip tagging.
//!
//! What it shows, kept vague on purpose:
//!   live on Share         "Live on Afterlight"
//!   in a fullscreen game  "Clipping <game> with Afterlight"
//!   otherwise             a rotating phrase
//! plus "N clips this week" (optional) and a button to the Afterlight site.
//!
//! On/off: "discord" (default off) and "discord_clip_count" (default on) in
//! settings.json.

use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, STILL_ACTIVE};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime};

/// The "Afterlight" application on discord.com/developers. Its name is what
/// shows after "Playing"; its art assets are `afterlight` and `live`.
const APP_ID: &str = "1576973808814784583";

const PHRASES: [&str; 30] = [
    "Afterlight is watching for the next big play",
    "Afterlight is rolling, just in case",
    "Letting Afterlight remember the good stuff",
    "Afterlight has the last 30 seconds covered",
    "Waiting on a moment worth an Afterlight clip",
    "Afterlight is on standby",
    "Nothing escapes Afterlight",
    "Afterlight is keeping the highlights warm",
    "Afterlight never blinks",
    "One keypress from an Afterlight clip",
    "Afterlight is ready when you are",
    "Afterlight saw that",
    "Afterlight is holding the replay",
    "If it happened, Afterlight caught it",
    "Afterlight is quietly recording",
    "Afterlight is on highlight duty",
    "Trusting Afterlight with the clutch moments",
    "Afterlight is waiting for greatness",
    "Afterlight remembers so you don't have to",
    "Afterlight is keeping receipts",
    "The Afterlight buffer is full of possibilities",
    "Afterlight is lurking in the tray",
    "Afterlight is ready for the replay",
    "Afterlight is saving room for a highlight",
    "Afterlight is on the lookout",
    "Afterlight is listening for the hotkey",
    "No moment left behind with Afterlight",
    "Afterlight is guarding the good bits",
    "Afterlight is idling with intent",
    "Afterlight is one step behind you, always",
];
const PHRASE_SECS: u64 = 300;
const TICK: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(30);

/// Apps that cover the screen but aren't games.
const NOT_GAMES: &[&str] = &[
    "afterlight.exe", "explorer.exe", "applicationframehost.exe", "searchhost.exe", "shellexperiencehost.exe",
    "startmenuexperiencehost.exe", "lockapp.exe", "textinputhost.exe",
    // browsers
    "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "opera.exe", "opera_gx.exe", "vivaldi.exe", "arc.exe",
    "iexplore.exe", "librewolf.exe", "waterfox.exe", "zen.exe",
    // Office and documents
    "powerpnt.exe", "winword.exe", "excel.exe", "onenote.exe", "outlook.exe", "olk.exe", "msaccess.exe", "mspub.exe",
    "visio.exe", "acrobat.exe", "acrord32.exe", "notepad.exe", "wordpad.exe",
    // video and music
    "vlc.exe", "mpc-hc.exe", "mpc-hc64.exe", "mpc-be.exe", "mpc-be64.exe", "mpv.exe", "potplayer.exe",
    "potplayer64.exe", "potplayermini.exe", "potplayermini64.exe", "wmplayer.exe", "microsoft.media.player.exe",
    "video.ui.exe", "spotify.exe", "photos.exe",
    // chat, streaming, launchers, work
    "discord.exe", "obs64.exe", "teams.exe", "ms-teams.exe", "zoom.exe", "slack.exe", "steam.exe",
    "steamwebhelper.exe", "code.exe", "devenv.exe", "mstsc.exe", "vmware.exe", "vmconnect.exe",
];

static WAKE: OnceLock<Mutex<Sender<()>>> = OnceLock::new();

/// Something changed (settings, share, a new clip): update the status now.
pub fn poke() {
    if let Some(tx) = WAKE.get() {
        let _ = tx.lock().unwrap().send(());
    }
}

pub fn start() {
    let (tx, rx) = channel();
    if WAKE.set(Mutex::new(tx)).is_err() {
        return;
    }
    let _ = std::thread::Builder::new().name("discord".into()).spawn(move || run(rx));
}

struct Prefs {
    on: bool,
    clip_count: bool,
}

fn prefs() -> Prefs {
    let v = std::fs::read_to_string(crate::log::app_data_dir().join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null);
    let flag = |k: &str, d: bool| v.get(k).and_then(|b| b.as_bool()).unwrap_or(d);
    Prefs { on: flag("discord", false), clip_count: flag("discord_clip_count", true) }
}

fn run(rx: Receiver<()>) {
    let mut conn: Option<Conn> = None;
    let mut sent: Option<Value> = None;
    let mut last_try: Option<Instant> = None;
    let mut game = GameWatch::default();
    loop {
        let p = prefs();
        if !p.on || APP_ID.is_empty() {
            if let Some(mut c) = conn.take() {
                let _ = c.set_activity(Value::Null);
                log!("Discord status off");
            }
            sent = None;
        } else {
            if conn.is_none() && last_try.is_none_or(|t| t.elapsed() >= RETRY) {
                last_try = Some(Instant::now());
                conn = Conn::connect();
                sent = None;
            }
            if let Some(c) = conn.as_mut() {
                let act = activity(&p, game.current());
                if sent.as_ref() != Some(&act) {
                    match c.set_activity(act.clone()) {
                        Ok(()) => sent = Some(act),
                        Err(e) => {
                            log!("Discord status: {e}");
                            conn = None;
                        }
                    }
                }
            }
        }
        match rx.recv_timeout(TICK) {
            Ok(()) => std::thread::sleep(Duration::from_millis(300)), // let a burst of pokes settle
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        while rx.try_recv().is_ok() {}
    }
}

fn activity(p: &Prefs, game: Option<String>) -> Value {
    let live = crate::share::is_live();
    let details = if live {
        "Live on Afterlight".to_string()
    } else if let Some(g) = game {
        let g: String = g.chars().take(80).collect();
        format!("Clipping {g} with Afterlight")
    } else {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        PHRASES[(now / PHRASE_SECS) as usize % PHRASES.len()].to_string()
    };
    let mut assets = json!({ "large_image": "afterlight", "large_text": "Afterlight" });
    if live {
        assets["small_image"] = json!("live");
        assets["small_text"] = json!("Live");
    }
    let mut act = json!({ "details": details, "assets": assets, "instance": false });
    if p.clip_count {
        match clips_this_week() {
            0 => {}
            1 => act["state"] = json!("1 clip this week"),
            n => act["state"] = json!(format!("{n} clips this week")),
        }
    }
    let site = crate::share::site();
    if site.starts_with("https://") {
        act["buttons"] = json!([{ "label": "Get Afterlight", "url": site }]);
    }
    act
}

// ---- the game being played ----

/// Remembers the last fullscreen game, so alt-tabbing out of it doesn't
/// change the status; it's dropped when the game's process ends.
#[derive(Default)]
struct GameWatch {
    pid: u32,
    name: String,
    proc: Option<HANDLE>,
}

impl GameWatch {
    fn current(&mut self) -> Option<String> {
        let fg = crate::game_tag::capture_foreground();
        if fg.fullscreen && fg.pid != 0 && fg.pid != std::process::id() && fg.pid != self.pid {
            let exe = fg.exe_path.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if !exe.is_empty() && !NOT_GAMES.contains(&exe.as_str()) {
                let name = crate::game_tag::resolve(&fg).name;
                if !name.is_empty() && name != "Desktop" && name != "Unknown" {
                    self.forget();
                    self.proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, fg.pid).ok() };
                    if self.proc.is_some() {
                        self.pid = fg.pid;
                        self.name = name;
                    }
                }
            }
        }
        let h = self.proc?;
        let mut code = 0u32;
        let alive = unsafe { GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32 };
        if alive {
            Some(self.name.clone())
        } else {
            self.forget();
            None
        }
    }

    fn forget(&mut self) {
        if let Some(h) = self.proc.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        self.pid = 0;
        self.name.clear();
    }
}

// ---- clips this week, from clips.json ----

fn clips_this_week() -> usize {
    let cutoff = week_ago();
    crate::sidecar::Store::load()
        .clips
        .iter()
        .filter(|(_, m)| m.cropped_from.is_none())
        .filter_map(|(name, m)| m.recorded.clone().or_else(|| name.strip_prefix("Clip_").and_then(|s| s.get(..19)).map(String::from)))
        .filter(|d| d.as_str() >= cutoff.as_str())
        .count()
}

/// Local time 7 days ago as "YYYY-MM-DD_HH-MM-SS" (clip names use local time).
fn week_ago() -> String {
    unsafe {
        let now = GetLocalTime();
        let mut ft = FILETIME::default();
        if SystemTimeToFileTime(&now, &mut ft).is_err() {
            return String::new();
        }
        let t = (((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64).saturating_sub(7 * 24 * 3600 * 10_000_000);
        let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
        let mut st = Default::default();
        if FileTimeToSystemTime(&ft, &mut st).is_err() {
            return String::new();
        }
        format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond)
    }
}

// ---- Discord's local pipe ----

struct Conn {
    pipe: std::fs::File,
    nonce: u64,
}

impl Conn {
    fn connect() -> Option<Conn> {
        for i in 0..10 {
            let path = format!(r"\\.\pipe\discord-ipc-{i}");
            let Ok(pipe) = std::fs::OpenOptions::new().read(true).write(true).open(&path) else { continue };
            let mut c = Conn { pipe, nonce: 0 };
            match c.handshake() {
                Ok(()) => {
                    log!("Discord status connected");
                    return Some(c);
                }
                Err(e) => log!("Discord status: {e}"),
            }
        }
        None
    }

    fn handshake(&mut self) -> std::io::Result<()> {
        self.send(0, &json!({ "v": 1, "client_id": APP_ID }))?;
        let (op, v) = self.recv()?;
        if op == 1 && v["evt"] == "READY" {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("Discord said no: {}", v["message"].as_str().unwrap_or("unknown"))))
        }
    }

    /// `Value::Null` clears the status.
    fn set_activity(&mut self, activity: Value) -> std::io::Result<()> {
        self.nonce += 1;
        let msg = json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity },
            "nonce": self.nonce.to_string(),
        });
        self.send(1, &msg)?;
        let (_, v) = self.recv()?;
        if v["evt"] == "ERROR" {
            log!("Discord status refused: {}", v["data"]["message"].as_str().unwrap_or("unknown"));
        }
        Ok(())
    }

    fn send(&mut self, op: u32, v: &Value) -> std::io::Result<()> {
        let body = serde_json::to_vec(v)?;
        let mut frame = Vec::with_capacity(8 + body.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        self.pipe.write_all(&frame)?;
        self.pipe.flush()
    }

    /// Next reply; answers pings on the way. Op 2 means Discord closed us.
    fn recv(&mut self) -> std::io::Result<(u32, Value)> {
        loop {
            let mut head = [0u8; 8];
            self.pipe.read_exact(&mut head)?;
            let op = u32::from_le_bytes(head[..4].try_into().unwrap());
            let len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
            if len > 1 << 20 {
                return Err(std::io::Error::other("oversized message from Discord"));
            }
            let mut body = vec![0u8; len];
            self.pipe.read_exact(&mut body)?;
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            match op {
                3 => self.send(4, &v)?,
                2 => return Err(std::io::Error::other(format!("Discord closed the connection: {}", v["message"].as_str().unwrap_or(""))) ),
                _ => return Ok((op, v)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_fit_discord() {
        for p in PHRASES {
            assert!((2..=128).contains(&p.len()));
        }
        let long = "x".repeat(300);
        let a = activity(&Prefs { on: true, clip_count: false }, Some(long));
        assert!(a["details"].as_str().unwrap().len() <= 128);
    }
}
