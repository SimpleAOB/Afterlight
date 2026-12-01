//! Storage limit: when the clips folder grows past the size set in Settings
//! ("storage_limit_gb" in settings.json, 0 or missing = no limit), the oldest
//! clips are deleted until it fits again. Favorites are never deleted, and
//! neither is the newest clip or one written in the last minute (still being
//! saved, cropped or shrunk).
//!
//! Fit-to-size copies (`crate::fit`) count toward the limit and go first,
//! least recently used first, since they can be made again.
//!
//! The tray app runs this after every saved clip, at startup and when settings
//! change; the window runs it when it saves settings while the tray app is off.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::sidecar;
use crate::ui::library;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// The limit in bytes, or None when there is none.
pub fn limit_bytes() -> Option<u64> {
    let path = crate::brand::app_data_dir().join("settings.json");
    let gb = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("storage_limit_gb").and_then(|g| g.as_f64()))
        .unwrap_or(0.0);
    (gb >= 1.0).then(|| (gb * GB) as u64)
}

struct Entry {
    path: PathBuf,
    size: u64,
    /// "YYYY-MM-DD_HH-MM-SS": oldest sorts first.
    key: String,
    modified: SystemTime,
    favorite: bool,
}

/// Temp files of a save, crop or shrink in progress, and a shrink's original
/// waiting for the Recycle Bin.
fn is_work_file(name: &str) -> bool {
    [".av1-tmp", ".crop-tmp", ".h264-old"].iter().any(|t| name.contains(t))
}

fn scan(dir: &Path) -> Vec<Entry> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let store = sidecar::Store::load();
    let mut out = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if !path.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")) || is_work_file(&name) {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let meta = store.get(&path);
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let key = library::key_from_stem(&stem)
            .or_else(|| meta.as_ref().and_then(|m| m.recorded.as_deref()).and_then(library::normalize_key))
            .unwrap_or_else(|| library::key_from_mtime(&md));
        out.push(Entry {
            path,
            size: md.len(),
            key,
            modified: md.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            favorite: meta.is_some_and(|m| m.favorite),
        });
    }
    out
}

/// Bytes used by all clips (plus fit-to-size copies), and by favorites.
pub fn usage() -> (u64, u64) {
    let all = scan(&crate::brand::clips_dir());
    (all.iter().map(|e| e.size).sum::<u64>() + crate::fit::usage(), all.iter().filter(|e| e.favorite).map(|e| e.size).sum())
}

/// Which clips go so that `total` fits in `limit`: oldest first, never a
/// favorite, the newest clip or one changed in the last minute.
fn pick(mut all: Vec<Entry>, limit: u64, now: SystemTime) -> Vec<Entry> {
    let mut total: u64 = all.iter().map(|e| e.size).sum();
    if total <= limit {
        return Vec::new();
    }
    all.sort_by(|a, b| a.key.cmp(&b.key));
    let newest = all.len().saturating_sub(1);
    let mut out = Vec::new();
    for (i, e) in all.into_iter().enumerate() {
        if total <= limit {
            break;
        }
        let recent = now.duration_since(e.modified).map_or(true, |age| age < Duration::from_secs(60));
        if e.favorite || i == newest || recent {
            continue;
        }
        total -= e.size;
        out.push(e);
    }
    out
}

static RUNNING: Mutex<()> = Mutex::new(());

/// Deletes the oldest clips until the folder fits the limit. Returns the
/// deleted files and their sizes (for the log).
pub fn enforce() -> Vec<(PathBuf, u64)> {
    let Some(limit) = limit_bytes() else { return Vec::new() };
    let Ok(_one_at_a_time) = RUNNING.lock() else { return Vec::new() };
    let dir = crate::brand::clips_dir();
    crate::fit::prune(None);
    let clips = scan(&dir);
    let clip_bytes: u64 = clips.iter().map(|e| e.size).sum();
    // Fit-to-size copies go before any clip.
    let over = (clip_bytes + crate::fit::usage()).saturating_sub(limit);
    if over > 0 && crate::fit::evict(over) > 0 {
        crate::log!("Storage limit: deleted fit-to-size copies");
    }
    let limit = limit.saturating_sub(crate::fit::usage());
    let mut deleted = Vec::new();
    for e in pick(clips, limit, SystemTime::now()) {
        // Permanently: the Recycle Bin would keep the space in use.
        if std::fs::remove_file(&e.path).is_ok() {
            let stem = e.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let _ = std::fs::remove_file(crate::ui::paths::thumb_path(&stem));
            deleted.push((e.path, e.size));
        }
    }
    if !deleted.is_empty() {
        let names: Vec<String> = deleted.iter().filter_map(|(p, _)| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
        let _ = sidecar::update(|s| s.clips.retain(|k, _| !names.iter().any(|n| n.eq_ignore_ascii_case(k))));
        crate::fit::prune(None);
    }
    deleted
}

/// One log line for what `enforce` did, or None if it did nothing.
pub fn summary(deleted: &[(PathBuf, u64)]) -> Option<String> {
    if deleted.is_empty() {
        return None;
    }
    let bytes: u64 = deleted.iter().map(|(_, s)| s).sum();
    Some(format!("Storage limit: deleted {} old clip(s), {:.1} GB", deleted.len(), bytes as f64 / GB))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(key: &str, size: u64, favorite: bool) -> Entry {
        Entry { path: PathBuf::from(format!("{key}.mp4")), size, key: key.into(), modified: SystemTime::UNIX_EPOCH, favorite }
    }

    #[test]
    fn oldest_go_first_and_favorites_stay() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        let all = vec![e("2026-01-03", 10, false), e("2026-01-01", 10, true), e("2026-01-02", 10, false), e("2026-01-04", 10, false)];
        let gone: Vec<String> = pick(all, 25, now).into_iter().map(|e| e.key).collect();
        assert_eq!(gone, ["2026-01-02", "2026-01-03"]);
    }

    #[test]
    fn newest_and_favorites_are_kept_even_over_the_limit() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        let all = vec![e("2026-01-01", 50, true), e("2026-01-02", 50, false)];
        assert!(pick(all, 10, now).is_empty());
    }

    #[test]
    fn under_the_limit_nothing_goes() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        assert!(pick(vec![e("2026-01-01", 5, false), e("2026-01-02", 5, false)], 10, now).is_empty());
    }
}
