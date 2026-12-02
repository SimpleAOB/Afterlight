//! Info about each clip (game, length, resolution...), kept in ONE file,
//! %LOCALAPPDATA%\Afterlight\clips.json, instead of a .json next to
//! every clip, so the clips folder holds only videos. The recorder writes an
//! entry when it saves a clip; the Clip History window reads, renames and
//! removes entries. Entries are keyed by the clip's file name.
//!
//! Older clips have a Clip_....json next to them: `read` still finds those,
//! and `migrate` moves them into the store and deletes the loose files.
//!
//! Shared by the recorder and the UI crate (ui/ includes this file by path),
//! so it only depends on std, serde and serde_json.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClipMeta {
    /// Friendly game name, e.g. "Counter-Strike 2".
    #[serde(default)]
    pub game: String,
    /// Executable file name of the foreground app, e.g. "cs2.exe".
    #[serde(default)]
    pub exe: String,
    /// Steam app id when the game was launched from a Steam library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_appid: Option<u32>,
    #[serde(default)]
    pub duration: f64,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub fps: u32,
    /// Set when this clip was cropped from another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cropped_from: Option<String>,
    /// When the clip was recorded ("YYYY-MM-DD_HH-MM-SS"), kept once the file is renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded: Option<String>,
    /// Title shown in Clip History (the file name stays as it is).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Starred in Clip History: never deleted by the storage limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub favorite: bool,
    /// Anything else (fields added later are kept when the entry is rewritten).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub clips: BTreeMap<String, ClipMeta>,
}

pub fn store_path() -> PathBuf {
    crate::brand::app_data_dir().join("clips.json")
}

/// The old per-clip info file (Clip_....json next to Clip_....mp4).
pub fn sidecar_path(clip: &Path) -> PathBuf {
    clip.with_extension("json")
}

fn name_of(clip: &Path) -> String {
    clip.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Entries are matched by file name without caring about letter case (Windows).
fn find<'a>(store: &'a Store, name: &str) -> Option<&'a ClipMeta> {
    store.clips.get(name).or_else(|| store.clips.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
}

impl Store {
    pub fn load() -> Store {
        std::fs::read_to_string(store_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    /// Info for a clip: the store first, then an old .json next to it.
    pub fn get(&self, clip: &Path) -> Option<ClipMeta> {
        find(self, &name_of(clip)).cloned().or_else(|| read_loose(clip))
    }

    fn save(&self) -> std::io::Result<()> {
        let path = store_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        // Write a temp file and swap it in, so a reader never sees half a file.
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, text)?;
        let mut last = Ok(());
        for _ in 0..20 {
            last = std::fs::rename(&tmp, &path);
            if last.is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(25)); // the other process is reading it
        }
        let _ = std::fs::remove_file(&tmp);
        last
    }
}

/// Load, change, save. Both processes go through this, and it re-reads the file
/// right before changing it, so their edits don't undo each other.
pub fn update<R>(f: impl FnOnce(&mut Store) -> R) -> std::io::Result<R> {
    let lock = store_path().with_extension("lock");
    if let Some(dir) = lock.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // A tiny cross-process lock: create_new fails while another writer holds it.
    let mut held = false;
    for _ in 0..80 {
        if std::fs::OpenOptions::new().write(true).create_new(true).open(&lock).is_ok() {
            held = true;
            break;
        }
        // A lock older than 5 s is left over from a crash.
        if std::fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 5) {
            let _ = std::fs::remove_file(&lock);
            continue;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let mut store = Store::load();
    let r = f(&mut store);
    let saved = store.save();
    if held {
        let _ = std::fs::remove_file(&lock);
    }
    saved.map(|_| r)
}

fn read_loose(clip: &Path) -> Option<ClipMeta> {
    let text = std::fs::read_to_string(sidecar_path(clip)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn read(clip: &Path) -> Option<ClipMeta> {
    Store::load().get(clip)
}

pub fn write(clip: &Path, meta: &ClipMeta) -> std::io::Result<()> {
    let name = name_of(clip);
    let meta = meta.clone();
    update(|s| {
        s.clips.retain(|k, _| !k.eq_ignore_ascii_case(&name));
        s.clips.insert(name, meta);
    })?;
    // An old loose file would otherwise shadow nothing but still clutter the folder.
    let _ = std::fs::remove_file(sidecar_path(clip));
    Ok(())
}

#[allow(dead_code)] // used by the UI crate
pub fn remove(clip: &Path) {
    let name = name_of(clip);
    let _ = update(|s| s.clips.retain(|k, _| !k.eq_ignore_ascii_case(&name)));
    let _ = std::fs::remove_file(sidecar_path(clip));
}

/// Stars or unstars a clip.
#[allow(dead_code)] // used by the UI crate
pub fn set_favorite(clip: &Path, on: bool) -> std::io::Result<()> {
    let mut meta = read(clip).unwrap_or_default();
    meta.favorite = on;
    write(clip, &meta)
}

/// Sets or clears (empty) the clip's title.
#[allow(dead_code)] // used by the UI crate
pub fn set_title(clip: &Path, title: &str) -> std::io::Result<()> {
    let mut meta = read(clip).unwrap_or_default();
    let t = title.trim();
    meta.title = (!t.is_empty()).then(|| t.to_string());
    write(clip, &meta)
}

/// The clip file was renamed: move its entry (and pick up an old loose file).
#[allow(dead_code)] // used by the UI crate
pub fn rename(old: &Path, new: &Path) {
    let loose = read_loose(old);
    let (from, to) = (name_of(old), name_of(new));
    let _ = update(|s| {
        let key = s.clips.keys().find(|k| k.eq_ignore_ascii_case(&from)).cloned();
        if let Some(m) = key.and_then(|k| s.clips.remove(&k)).or(loose) {
            s.clips.insert(to, m);
        }
    });
    let _ = std::fs::remove_file(sidecar_path(old));
}

/// Moves every Clip_....json that sits next to its .mp4 in `dir` into the
/// store, then deletes those files. Returns how many were moved.
pub fn migrate(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut found: Vec<(PathBuf, String, ClipMeta)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")) {
            continue;
        }
        let clip = p.with_extension("mp4");
        if !clip.exists() {
            continue; // not ours, or the clip is gone: leave it alone
        }
        if let Some(m) = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str::<ClipMeta>(&t).ok()) {
            found.push((p, name_of(&clip), m));
        }
    }
    if found.is_empty() {
        return 0;
    }
    let moved: Vec<PathBuf> = found.iter().map(|(p, _, _)| p.clone()).collect();
    let ok = update(|s| {
        for (_, name, m) in found {
            // An entry already in the store is newer than the loose file.
            if find(s, &name).is_none() {
                s.clips.insert(name, m);
            }
        }
    });
    if ok.is_err() {
        return 0;
    }
    for p in &moved {
        let _ = std::fs::remove_file(p);
    }
    moved.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_keeps_unknown_fields() {
        let s: Store = serde_json::from_str(r#"{"clips":{"Clip_a.mp4":{"game":"X","duration":30,"new_field":1}}}"#).unwrap();
        let m = find(&s, "clip_A.MP4").unwrap();
        assert_eq!(m.game, "X");
        assert!(serde_json::to_string(&s).unwrap().contains("new_field"));
    }
}
