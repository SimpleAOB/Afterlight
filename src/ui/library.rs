//! The clips on disk, grouped by game, and the window's own small settings
//! file (history.json, shared with the old egui window: same fields).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ui::paths;
use crate::sidecar;

pub const UNTAGGED: &str = "Untagged";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortKey {
    #[default]
    Date,
    Game,
    Length,
    Size,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ProbeRec {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub size: u64,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HistorySettings {
    #[serde(default)]
    pub steamgriddb_key: String,
    /// Game name as tagged -> name shown.
    #[serde(default)]
    pub renames: BTreeMap<String, String>,
    #[serde(default)]
    pub sort: SortKey,
    #[serde(default = "yes")]
    pub desc: bool,
    #[serde(default)]
    pub poster_misses: BTreeSet<String>,
    #[serde(default)]
    pub probes: BTreeMap<String, ProbeRec>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn history_path() -> PathBuf {
    paths::app_data_dir().join("history.json")
}

impl HistorySettings {
    pub fn load() -> Self {
        std::fs::read_to_string(history_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| HistorySettings { desc: true, ..Default::default() })
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(paths::app_data_dir());
        if let Ok(t) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(history_path(), t);
        }
    }

    pub fn display_game(&self, raw: &str) -> String {
        if let Some(r) = self.renames.get(raw) {
            return r.clone();
        }
        if raw.is_empty() { UNTAGGED.to_string() } else { raw.to_string() }
    }
}

/// One clip as the web UI sees it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Clip {
    pub path: PathBuf,
    pub file: String,
    pub stem: String,
    /// Sortable "YYYY-MM-DD_HH-MM-SS".
    pub key: String,
    /// The file no longer has the Clip_<date>_<time> name.
    pub renamed: bool,
    /// Title set in Clip History, if any.
    pub title: Option<String>,
    pub game: String,
    pub game_raw: String,
    pub size: u64,
    pub duration: Option<f64>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub cropped_from: Option<String>,
    /// Re-encoded to AV1 by the recorder.
    pub av1: bool,
    /// Starred: never deleted by the storage limit.
    pub favorite: bool,
    pub thumb: Option<PathBuf>,
    /// The game session it was saved in (fullscreen apps only).
    pub session: Option<String>,
    /// Separate audio tracks: what the main track has in it now (None = only one track).
    pub audio: Option<AudioMix>,
    /// Last write time (ms since 1970), part of the player's file address so
    /// a changed file isn't served from cache.
    pub modified: u64,
    #[serde(skip)]
    pub steam_appid: Option<u32>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct AudioMix {
    pub mic: bool,
    pub voice: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Game {
    pub raw: String,
    pub name: String,
    pub count: usize,
    pub latest: String,
    pub poster: Option<PathBuf>,
    pub poster_is_user: bool,
    #[serde(skip)]
    pub steam_appid: Option<u32>,
}

/// "Clip_2026-11-24_19-35-28[_trim]" -> "2026-11-24_19-35-28"
pub fn key_from_stem(stem: &str) -> Option<String> {
    let key = stem.strip_prefix("Clip_")?.get(..19)?;
    normalize_key(key)
}

/// Any text holding a date and time (six numbers: y m d h m s) -> "YYYY-MM-DD_HH-MM-SS".
pub fn normalize_key(text: &str) -> Option<String> {
    let nums: Vec<u32> = text.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
    if nums.len() < 6 || nums[0] < 1970 || !(1..=12).contains(&nums[1]) || !(1..=31).contains(&nums[2]) || nums[3] > 23 || nums[4] > 59 || nums[5] > 60 {
        return None;
    }
    Some(format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]))
}

/// File modified time in local time, as a key.
pub fn key_from_mtime(md: &std::fs::Metadata) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let Ok(t) = md.modified() else { return String::new() };
    let Ok(since) = t.duration_since(std::time::UNIX_EPOCH) else { return String::new() };
    let ft100 = since.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ft100 as u32, dwHighDateTime: (ft100 >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
    }
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond)
}

pub fn scan(dir: &Path, hs: &HistorySettings) -> Vec<Clip> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    let store = sidecar::Store::load();
    for e in rd.flatten() {
        let path = e.path();
        if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")) {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let file = e.file_name().to_string_lossy().into_owned();
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        // Work files: a trim being written, or an AV1 shrink being written or swapped in.
        if stem.ends_with(".crop-tmp") || stem.ends_with(".audio-tmp") || stem.ends_with(".av1-tmp") || stem.ends_with(".h264-old") {
            continue;
        }
        let meta = store.get(&path);
        let from_name = key_from_stem(&stem);
        let renamed = from_name.is_none();
        let key = from_name
            .or_else(|| meta.as_ref().and_then(|m| m.recorded.as_deref()).and_then(normalize_key))
            .unwrap_or_else(|| key_from_mtime(&md));
        let game_raw = meta.as_ref().map(|m| m.game.clone()).unwrap_or_default();
        let thumb = paths::thumb_path(&stem);
        if !thumb.exists() {
            let _ = std::fs::remove_file(paths::old_thumb_path(&stem));
        }
        let mut c = Clip {
            path,
            file,
            stem: stem.clone(),
            key,
            renamed,
            title: meta.as_ref().and_then(|m| m.title.clone()),
            game: hs.display_game(&game_raw),
            game_raw,
            size: md.len(),
            duration: None,
            width: 0,
            height: 0,
            fps: 0,
            cropped_from: meta.as_ref().and_then(|m| m.cropped_from.clone()),
            av1: meta.as_ref().and_then(|m| m.extra.get("shrink")).and_then(|v| v.as_str()) == Some("av1"),
            favorite: meta.as_ref().is_some_and(|m| m.favorite),
            thumb: thumb.exists().then_some(thumb),
            session: meta.as_ref().and_then(|m| m.extra.get("session")).and_then(|v| v.as_str()).map(String::from),
            audio: meta.as_ref().and_then(|m| m.extra.get("audio")).filter(|a| a.get("tracks").and_then(|t| t.as_array()).is_some_and(|t| t.len() >= 4)).map(|a| AudioMix {
                mic: a.get("mic").and_then(|v| v.as_bool()).unwrap_or(true),
                voice: a.get("voice").and_then(|v| v.as_bool()).unwrap_or(true),
            }),
            modified: md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0),
            steam_appid: meta.as_ref().and_then(|m| m.steam_appid),
        };
        if let Some(m) = &meta {
            c.duration = (m.duration > 0.0).then_some(m.duration);
            (c.width, c.height, c.fps) = (m.width, m.height, m.fps);
        }
        if c.duration.is_none() {
            if let Some(p) = hs.probes.get(&stem).filter(|p| p.size == c.size) {
                c.duration = Some(p.duration);
                (c.width, c.height, c.fps) = (p.width, p.height, p.fps);
            }
        }
        out.push(c);
    }
    out.sort_by(|a, b| b.key.cmp(&a.key));
    out
}

/// Groups clips by game, most recently played first; Untagged last.
pub fn games(clips: &[Clip], hs: &HistorySettings) -> Vec<Game> {
    let mut map: BTreeMap<String, Game> = BTreeMap::new();
    for c in clips {
        let g = map.entry(c.game_raw.clone()).or_insert_with(|| Game {
            raw: c.game_raw.clone(),
            name: hs.display_game(&c.game_raw),
            count: 0,
            latest: String::new(),
            poster: None,
            poster_is_user: false,
            steam_appid: None,
        });
        g.count += 1;
        if c.key > g.latest {
            g.latest = c.key.clone();
        }
        if g.steam_appid.is_none() {
            g.steam_appid = c.steam_appid;
        }
    }
    let mut v: Vec<Game> = map.into_values().collect();
    for g in &mut v {
        if !g.raw.is_empty() {
            g.poster_is_user = crate::ui::posters::user_file(&g.raw).is_some();
            g.poster = crate::ui::posters::find_local(&g.raw, g.steam_appid);
        }
    }
    v.sort_by(|a, b| a.raw.is_empty().cmp(&b.raw.is_empty()).then(b.latest.cmp(&a.latest)));
    v
}

/// A free name for a trimmed copy: Clip_..._trim.mp4, Clip_..._trim2.mp4, ...
pub fn crop_path(src: &Path) -> PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = src.parent().map(Path::to_path_buf).unwrap_or_default();
    for n in 1.. {
        let name = if n == 1 { format!("{stem}_trim.mp4") } else { format!("{stem}_trim{n}.mp4") };
        let p = dir.join(name);
        if !p.exists() {
            return p;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(key_from_stem("Clip_2026-11-24_19-35-28").as_deref(), Some("2026-11-24_19-35-28"));
        assert_eq!(key_from_stem("Clip_2026-11-24_00-05-00_crop").as_deref(), Some("2026-11-24_00-05-00"));
        assert!(key_from_stem("Ace on Mirage").is_none());
        assert_eq!(normalize_key("2026-11-24T19:35:28").as_deref(), Some("2026-11-24_19-35-28"));
        assert!(normalize_key("holiday").is_none());
    }

    #[test]
    fn old_history_json_still_reads() {
        let h: HistorySettings = serde_json::from_str(r#"{"sort":"Size","desc":false,"renames":{"cs2":"CS2"},"window":{"w":3}}"#).unwrap();
        assert_eq!(h.sort, SortKey::Size);
        assert_eq!(h.display_game("cs2"), "CS2");
        assert_eq!(h.display_game(""), UNTAGGED);
        assert!(serde_json::to_string(&h).unwrap().contains("\"window\""));
    }
}
