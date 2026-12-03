//! Everything the web UI can ask the Rust side to do (window.__TAURI__.core.invoke).
//! Errors come back to JavaScript as plain sentences.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

use crate::ui::library::{self, HistorySettings, SortKey};
use crate::ui::settings::{self, UserSettings};
use crate::sidecar;
use crate::ui::{media, paths, posters, shell};

/// Games whose poster was looked up online this session (so it's asked once).
#[derive(Default)]
pub struct Session {
    pub poster_tried: Mutex<std::collections::BTreeSet<String>>,
    pub initial_view: Mutex<String>,
    /// Opened after a game closed: the session whose clips to show.
    pub initial_session: Mutex<Option<String>>,
}

type Res<T> = Result<T, String>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Recorder {
    running: bool,
    hotkey: String,
    clip_seconds: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Library {
    clips_dir: PathBuf,
    clips: Vec<library::Clip>,
    games: Vec<library::Game>,
    sort: SortKey,
    desc: bool,
    recorder: Recorder,
}

/// Only files in the clips folder can be changed from the UI.
fn clip_path(p: &str) -> Res<PathBuf> {
    let path = PathBuf::from(p);
    let dir = paths::clips_dir();
    let ok = path.parent().is_some_and(|d| d.eq(&dir) || std::fs::canonicalize(d).ok() == std::fs::canonicalize(&dir).ok())
        && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
    if !ok {
        return Err("Not in the clips folder".into());
    }
    if !path.exists() {
        return Err("Clip not found".into());
    }
    Ok(path)
}

fn stem_of(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

#[tauri::command]
pub async fn list_library(app: AppHandle, session: State<'_, Session>) -> Res<Library> {
    let dir = paths::clips_dir();
    // Old clips have a .json next to them: move those into the one store in AppData.
    let moved = sidecar::migrate(&dir);
    if moved > 0 {
        paths::log(&format!("Moved {moved} clip info files into clips.json"));
    }
    let mut hs = HistorySettings::load();
    let mut clips = library::scan(&dir, &hs);

    // Clips without an info file (older ones): read length and size once, then remember them.
    let missing: Vec<(usize, PathBuf)> = clips.iter().enumerate().filter(|(_, c)| c.duration.is_none()).map(|(i, c)| (i, c.path.clone())).collect();
    if !missing.is_empty() {
        let probed = media::with_mf(move || missing.into_iter().map(|(i, p)| (i, media::probe(&p).ok())).collect::<Vec<_>>());
        for (i, p) in probed {
            let Some(p) = p else { continue };
            let c = &mut clips[i];
            c.duration = Some(p.duration);
            (c.width, c.height, c.fps) = (p.width, p.height, p.fps);
            hs.probes.insert(c.stem.clone(), library::ProbeRec { duration: p.duration, width: p.width, height: p.height, fps: p.fps, size: c.size });
        }
        hs.save();
    }

    let games = library::games(&clips, &hs);

    // Once per window: drop fit-to-size copies of clips that are gone or changed.
    static PRUNED: std::sync::Once = std::sync::Once::new();
    PRUNED.call_once(|| {
        let d: std::collections::BTreeMap<String, f64> =
            clips.iter().filter_map(|c| Some((c.path.file_name()?.to_string_lossy().to_lowercase(), c.duration?))).collect();
        std::thread::spawn(move || crate::fit::prune(Some(&d)));
    });

    // Posters for games that have none yet, when the user added a SteamGridDB key.
    if !hs.steamgriddb_key.trim().is_empty() {
        let mut tried = session.poster_tried.lock().unwrap();
        let todo: Vec<(String, Option<u32>)> = games
            .iter()
            .filter(|g| g.poster.is_none() && !g.raw.is_empty() && !hs.poster_misses.contains(&g.raw) && tried.insert(g.raw.clone()))
            .map(|g| (g.raw.clone(), g.steam_appid))
            .collect();
        if !todo.is_empty() {
            let key = hs.steamgriddb_key.clone();
            std::thread::spawn(move || {
                let mut got = false;
                for (game, appid) in todo {
                    match posters::fetch_online(&key, &game, appid) {
                        Ok(Some(_)) => got = true,
                        Ok(None) => {
                            let mut hs = HistorySettings::load();
                            hs.poster_misses.insert(game);
                            hs.save();
                        }
                        Err(e) => paths::log(&format!("Poster for {game}: {e}")),
                    }
                }
                if got {
                    let _ = app.emit("library-changed", ());
                }
            });
        }
    }

    let us = UserSettings::load();
    Ok(Library {
        clips_dir: dir,
        clips,
        games,
        sort: hs.sort,
        desc: hs.desc,
        recorder: Recorder { running: settings::recorder_running(), hotkey: us.hotkey.label(), clip_seconds: us.clip_seconds },
    })
}

#[tauri::command]
pub fn initial_view(session: State<'_, Session>) -> String {
    session.initial_view.lock().unwrap().clone()
}

#[tauri::command]
pub fn initial_session(session: State<'_, Session>) -> Option<String> {
    session.initial_session.lock().unwrap().take()
}

#[tauri::command]
pub fn set_sort(sort: SortKey, desc: bool) {
    let mut hs = HistorySettings::load();
    hs.sort = sort;
    hs.desc = desc;
    hs.save();
}

/// A thumbnail the web view made (JPEG, base64). Saved where the old window kept them.
#[tauri::command]
pub async fn save_thumb(stem: String, jpeg_base64: String) -> Res<PathBuf> {
    if stem.contains(['/', '\\']) || stem.contains("..") {
        return Err("Bad clip name".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(jpeg_base64).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(paths::thumbs_dir()).map_err(|e| e.to_string())?;
    let p = paths::thumb_path(&stem);
    std::fs::write(&p, bytes).map_err(|e| e.to_string())?;
    Ok(p)
}

#[tauri::command]
pub async fn keyframes(path: String) -> Res<Vec<f64>> {
    let p = clip_path(&path)?;
    media::with_mf(move || media::keyframes(&p)).map_err(|e| e.to_string())
}

/// The player or trim view opened a clip (or closed it, with no path). The
/// tray app waits to swap in a clip's AV1 version until it isn't open here.
#[tauri::command]
pub fn set_viewing(slot: String, path: Option<String>) {
    crate::viewing::set(&slot, path.map(PathBuf::from));
}

#[derive(Serialize)]
pub struct Cropped {
    stem: String,
    path: PathBuf,
    duration: f64,
}

/// Saves [start, end) without re-encoding: as a new clip next to the
/// original, or with `replace`, in place of the original (which goes to the
/// Recycle Bin).
#[tauri::command]
pub async fn crop_clip(path: String, start: f64, end: f64, replace: Option<bool>) -> Res<Cropped> {
    let src = clip_path(&path)?;
    if !(end - start >= 0.3) || start < 0.0 {
        return Err("Selection too short".into());
    }
    let replace = replace.unwrap_or(false);
    let dst = if replace { src.clone() } else { library::crop_path(&src) };
    let tmp = dst.with_extension("crop-tmp.mp4");
    let (s2, t2) = (src.clone(), tmp.clone());
    let r = media::with_mf(move || media::trim(&s2, &t2, start, end));
    let secs = match r {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            paths::log(&format!("Trim of {} failed: {e}", src.display()));
            return Err(e.to_string());
        }
    };
    let mut meta = sidecar::read(&src).unwrap_or_default();
    if meta.recorded.is_none() {
        meta.recorded = library::key_from_stem(&stem_of(&src));
    }
    if replace {
        // The player may still be letting go of the file; give it a moment.
        let s2 = src.clone();
        let mut gone = Err(String::new());
        for _ in 0..10 {
            let s3 = s2.clone();
            gone = media::with_mf(move || shell::recycle(&[s3.as_path()]));
            if gone.is_ok() && !s2.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if let Err(e) = gone {
            let _ = std::fs::remove_file(&tmp);
            return Err(if e.is_empty() { "The clip is in use. Close it and try again.".into() } else { e });
        }
        let _ = std::fs::remove_file(paths::thumb_path(&stem_of(&src)));
    }
    std::fs::rename(&tmp, &dst).map_err(|e| e.to_string())?;
    meta.duration = secs;
    if !replace {
        meta.favorite = false;
        meta.cropped_from = Some(src.file_name().unwrap_or_default().to_string_lossy().into_owned());
    }
    let _ = sidecar::write(&dst, &meta);
    paths::log(&format!("Trimmed {} to {} ({secs:.2} s)", src.display(), dst.display()));
    if replace {
        // Copies made from the untrimmed clip no longer match it.
        let mut d = std::collections::BTreeMap::new();
        d.insert(dst.file_name().unwrap_or_default().to_string_lossy().to_lowercase(), secs);
        crate::fit::prune(Some(&d));
    }
    Ok(Cropped { stem: stem_of(&dst), path: dst, duration: secs })
}

/// Rebuilds the clip's main audio track from its separate tracks, with or
/// without the mic and voice chat. Video and the separate tracks are copied.
#[tauri::command]
pub async fn set_clip_audio(path: String, mic: bool, voice: bool) -> Res<()> {
    let src = clip_path(&path)?;
    let tmp = src.with_extension("audio-tmp.mp4");
    let (s2, t2) = (src.clone(), tmp.clone());
    let t0 = std::time::Instant::now();
    if let Err(e) = media::with_mf(move || media::remix(&s2, &t2, mic, voice)) {
        let _ = std::fs::remove_file(&tmp);
        paths::log(&format!("Audio change of {} failed: {e}", src.display()));
        return Err(e.message().to_string());
    }
    // The player may still be letting go of the file; give it a moment.
    let mut done = Err(std::io::Error::other("busy"));
    for _ in 0..15 {
        done = std::fs::rename(&tmp, &src);
        if done.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if let Err(e) = done {
        let _ = std::fs::remove_file(&tmp);
        paths::log(&format!("Couldn't replace {}: {e}", src.display()));
        return Err("The clip is in use. Close it and try again.".into());
    }
    let mut meta = sidecar::read(&src).unwrap_or_default();
    if meta.recorded.is_none() {
        meta.recorded = library::key_from_stem(&stem_of(&src));
    }
    let audio = meta.extra.entry("audio").or_insert_with(|| serde_json::json!({ "tracks": crate::tracks::KEYS }));
    audio["mic"] = serde_json::Value::Bool(mic);
    audio["voice"] = serde_json::Value::Bool(voice);
    let _ = sidecar::write(&src, &meta);
    // Fit to size copies have the old sound.
    crate::fit::forget(&src.file_name().unwrap_or_default().to_string_lossy());
    paths::log(&format!("Audio of {}: mic {}, voice chat {} ({} ms)", src.display(), if mic { "on" } else { "off" }, if voice { "on" } else { "off" }, t0.elapsed().as_millis()));
    Ok(())
}

#[derive(Serialize)]
pub struct Renamed {
    stem: String,
    path: PathBuf,
}

/// Renames the clip (and its info file and cached thumbnail). The recording
/// date is kept in the info file so sorting by date still works.
#[tauri::command]
pub async fn rename_clip(path: String, name: String) -> Res<Renamed> {
    let src = clip_path(&path)?;
    let name = name.trim().trim_end_matches(".mp4").trim().to_string();
    if name.is_empty() || name.chars().any(|c| "<>:\"/\\|?*".contains(c) || (c as u32) < 32) || name.ends_with('.') {
        return Err("Invalid file name".into());
    }
    let dst = src.with_file_name(format!("{name}.mp4"));
    if dst == src {
        return Ok(Renamed { stem: name, path: dst });
    }
    if dst.exists() && !dst.to_string_lossy().eq_ignore_ascii_case(&src.to_string_lossy()) {
        return Err("Name already taken".into());
    }
    let old_stem = stem_of(&src);
    let meta = sidecar::read(&src);
    std::fs::rename(&src, &dst).map_err(|e| match e.raw_os_error() {
        Some(32) => "The clip is open in another app. Close it and try again.".to_string(),
        _ => e.to_string(),
    })?;
    sidecar::rename(&src, &dst);
    crate::fit::renamed(&src, &dst);
    // Keep the recording date, which was only in the old file name.
    if let Some(key) = library::key_from_stem(&old_stem) {
        let mut m = meta.unwrap_or_default();
        if m.recorded.is_none() {
            m.recorded = Some(key);
            let _ = sidecar::write(&dst, &m);
        }
    }
    let _ = std::fs::rename(paths::thumb_path(&old_stem), paths::thumb_path(&name));
    Ok(Renamed { stem: name, path: dst })
}

#[tauri::command]
pub async fn delete_clip(path: String) -> Res<()> {
    let p = clip_path(&path)?;
    let stem = stem_of(&p);
    let p2 = p.clone();
    media::with_mf(move || shell::recycle(&[p2.as_path()]))?;
    sidecar::remove(&p);
    let _ = std::fs::remove_file(paths::thumb_path(&stem));
    std::thread::spawn(|| crate::fit::prune(None));
    Ok(())
}

/// Stars or unstars a clip. Starred clips are never deleted by the storage limit.
#[tauri::command]
pub async fn set_favorite(path: String, on: bool) -> Res<()> {
    let p = clip_path(&path)?;
    sidecar::set_favorite(&p, on).map_err(|e| format!("Couldn't save: {e}"))
}

/// Sets the clip's title (empty clears it). Only stored in clips.json.
#[tauri::command]
pub async fn set_clip_title(path: String, title: String) -> Res<()> {
    let p = clip_path(&path)?;
    if title.chars().count() > 120 {
        return Err("Too long".into());
    }
    sidecar::set_title(&p, &title).map_err(|e| format!("Couldn't save: {e}"))
}

#[tauri::command]
pub async fn copy_file(path: String) -> Res<()> {
    let p = clip_path(&path)?;
    shell::copy_file(&p)
}

#[tauri::command]
pub async fn copy_text(text: String) -> Res<()> {
    shell::copy_text(&text)
}

#[tauri::command]
pub async fn show_in_folder(path: String) -> Res<()> {
    shell::show_in_folder(&clip_path(&path)?);
    Ok(())
}

#[tauri::command]
pub async fn open_external(path: String) -> Res<()> {
    shell::open(&clip_path(&path)?);
    Ok(())
}

#[tauri::command]
pub async fn open_clips_folder() -> Res<()> {
    let dir = paths::clips_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    shell::open(&dir);
    Ok(())
}

#[tauri::command]
pub fn rename_game(raw: String, name: String) {
    let mut hs = HistorySettings::load();
    let name = name.trim();
    if name.is_empty() || name == raw || (raw.is_empty() && name == library::UNTAGGED) {
        hs.renames.remove(&raw);
    } else {
        hs.renames.insert(raw, name.to_string());
    }
    hs.save();
}

/// The Open dialog, filtered to images. Needs its own STA thread.
#[tauri::command]
pub async fn pick_poster(game: String) -> Res<Option<PathBuf>> {
    let picked = std::thread::spawn(|| unsafe {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let p = shell::pick_image();
        CoUninitialize();
        p
    })
    .join()
    .map_err(|_| "The file dialog failed".to_string())?;
    let Some(src) = picked else { return Ok(None) };
    posters::set_user(&game, &src).map_err(|e| e.to_string())?;
    Ok(posters::user_file(&game))
}

#[tauri::command]
pub fn clear_poster(game: String) {
    posters::remove_user(&game);
}

#[tauri::command]
pub async fn fetch_poster(game: String) -> Res<Option<PathBuf>> {
    let mut hs = HistorySettings::load();
    if hs.steamgriddb_key.trim().is_empty() {
        return Err("Add a SteamGridDB key in Settings".into());
    }
    let clips = library::scan(&paths::clips_dir(), &hs);
    let appid = clips.iter().find(|c| c.game_raw == game).and_then(|c| c.steam_appid);
    let r = posters::fetch_online(&hs.steamgriddb_key, &game, appid)?;
    if r.is_some() {
        hs.poster_misses.remove(&game);
    } else {
        hs.poster_misses.insert(game);
    }
    hs.save();
    Ok(r)
}

// ---- fit to size ----

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FitPreview {
    width: u32,
    height: u32,
    fps: u32,
    /// Already made: asking again is instant.
    ready: bool,
    /// The clip is already under the size.
    fits: bool,
    error: Option<String>,
}

fn fit_request_parts(path: &str, start: Option<f64>, end: Option<f64>) -> Res<(PathBuf, f64, u64, f64, f64)> {
    let clip = clip_path(path)?;
    let size = std::fs::metadata(&clip).map(|m| m.len()).unwrap_or(0);
    let c2 = clip.clone();
    let dur = media::with_mf(move || media::probe(&c2)).map_err(|e| e.to_string())?.duration;
    let s = start.unwrap_or(0.0).max(0.0);
    let e = end.unwrap_or(dur).min(dur);
    Ok((clip, dur, size, s, e))
}

fn target_bytes(target_mb: f64) -> Res<u64> {
    if !(target_mb >= 1.0 && target_mb <= 10_000.0) {
        return Err("Pick a size from 1 MB".into());
    }
    Ok((target_mb * crate::fit::MB as f64) as u64)
}

/// What a copy at this size would look like (resolution, frame rate), without making it.
#[tauri::command]
pub async fn fit_preview(path: String, start: Option<f64>, end: Option<f64>, target_mb: f64) -> Res<FitPreview> {
    let target = target_bytes(target_mb)?;
    let (clip, dur, size, s, e) = fit_request_parts(&path, start, end)?;
    let full = s <= 0.05 && e >= dur - 0.05;
    let mut out = FitPreview { width: 0, height: 0, fps: 0, ready: false, fits: full && size <= target, error: None };
    if out.fits {
        return Ok(out);
    }
    if let Some((_, hit)) = crate::fit::find(&clip, dur, if full { 0.0 } else { s }, if full { dur } else { e }, target) {
        (out.width, out.height, out.fps, out.ready) = (hit.width, hit.height, hit.fps, true);
        return Ok(out);
    }
    let c2 = clip.clone();
    let src = media::with_mf(move || crate::fit::source(&c2)).map_err(|e| e.to_string())?;
    match crate::fit::plan(&src, crate::fit::video_budget(target, e - s, src.audio_bytes_per_sec)) {
        Ok(p) => (out.width, out.height, out.fps) = (p.width, p.height, p.fps),
        Err(msg) => out.error = Some(msg),
    }
    Ok(out)
}

/// Makes (or finds) a copy under `target_mb`. Sends "fit-progress" {pct, pass} while encoding.
#[tauri::command]
pub async fn fit_clip(app: AppHandle, path: String, start: Option<f64>, end: Option<f64>, target_mb: f64) -> Res<crate::fit::Made> {
    let target = target_bytes(target_mb)?;
    let (clip, dur, size, s, e) = fit_request_parts(&path, start, end)?;
    media::with_mf(move || {
        let req = crate::fit::Request { clip: &clip, clip_duration: dur, clip_size: size, start: s, end: e, target };
        let last = std::cell::Cell::new(std::time::Instant::now() - std::time::Duration::from_secs(1));
        let progress = |f: f64, pass: u32| {
            // At most ~10 updates a second.
            if last.get().elapsed().as_millis() >= 100 || f >= 1.0 {
                last.set(std::time::Instant::now());
                let _ = app.emit("fit-progress", serde_json::json!({ "pct": f, "pass": pass }));
            }
        };
        let r = crate::fit::make(&req, &progress);
        if let Err(e) = &r {
            if e != "Cancelled" {
                paths::log(&format!("Fit to size of {} failed: {e}", clip.display()));
            }
        }
        r
    })
}

#[tauri::command]
pub fn fit_cancel() {
    crate::fit::cancel();
}

/// A fit-to-size copy, or a clip.
fn copy_path(p: &str) -> Res<PathBuf> {
    let path = PathBuf::from(p);
    let in_sized = path.parent().is_some_and(|d| std::fs::canonicalize(d).ok() == std::fs::canonicalize(crate::fit::dir()).ok());
    if in_sized && path.is_file() {
        return Ok(path);
    }
    clip_path(p)
}

#[tauri::command]
pub async fn fit_copy_file(path: String) -> Res<()> {
    shell::copy_file(&copy_path(&path)?)
}

#[tauri::command]
pub async fn fit_show(path: String) -> Res<()> {
    shell::show_in_folder(&copy_path(&path)?);
    Ok(())
}

// ---- settings ----

#[derive(Serialize, Deserialize)]
pub struct SettingsView {
    #[serde(flatten)]
    user: UserSettings,
    #[serde(default)]
    autostart: bool,
    #[serde(default)]
    steamgriddb_key: String,
    #[serde(default)]
    recorder_running: bool,
    #[serde(default)]
    buffer_mb_per_sec: f64,
    /// Bytes in the clips folder, all clips and favorites.
    #[serde(default)]
    storage_used: u64,
    #[serde(default)]
    favorites_used: u64,
    /// Apps that have played sound, for the "Leave out" picker.
    #[serde(default)]
    audio_apps: Vec<String>,
    /// The GPU can encode AV1 (else shrinking runs on the CPU).
    #[serde(default)]
    hw_av1: bool,
    /// "H.264 on RTX 4070 · AV1 shrink on RTX 4070"
    #[serde(default)]
    encoders: String,
    /// Space shrinking has saved so far.
    #[serde(default)]
    shrink_saved: u64,
}

#[tauri::command]
pub fn get_settings() -> SettingsView {
    let (storage_used, favorites_used) = crate::storage::usage();
    SettingsView {
        user: UserSettings::load(),
        autostart: settings::autostart_enabled(),
        steamgriddb_key: HistorySettings::load().steamgriddb_key,
        recorder_running: settings::recorder_running(),
        buffer_mb_per_sec: settings::buffer_mb_per_sec(),
        storage_used,
        favorites_used,
        // Own thread: COM in MTA, away from the window's thread.
        audio_apps: std::thread::spawn(crate::proc_loopback::audio_apps).join().unwrap_or_default(),
        hw_av1: crate::shrink::has_hardware_av1(),
        encoders: crate::encoders::summary(),
        shrink_saved: crate::encoders::saved_bytes(),
    }
}

#[derive(Serialize)]
pub struct Saved {
    notified: bool,
}

#[tauri::command]
pub fn save_settings(settings: SettingsView) -> Res<Saved> {
    let mut user = settings.user;
    // The view-only fields come back in `extra` through the flatten; drop them.
    for k in ["autostart", "steamgriddb_key", "recorder_running", "buffer_mb_per_sec", "storage_used", "favorites_used", "audio_apps", "hw_av1", "encoders", "shrink_saved"] {
        user.extra.remove(k);
    }
    // Keep keys the recorder added since this window opened.
    let on_disk = UserSettings::load();
    for (k, v) in on_disk.extra {
        user.extra.entry(k).or_insert(v);
    }
    user.clamp();
    user.save().map_err(|e| format!("Couldn't save settings: {e}"))?;
    let mut hs = HistorySettings::load();
    if hs.steamgriddb_key != settings.steamgriddb_key {
        hs.steamgriddb_key = settings.steamgriddb_key;
        hs.poster_misses.clear();
        hs.save();
    }
    let notified = settings::notify_recorder();
    // The tray app applies a lowered storage limit itself; when it's off, do it here.
    if !notified {
        std::thread::spawn(|| {
            if let Some(line) = crate::storage::summary(&crate::storage::enforce()) {
                paths::log(&line);
            }
        });
    }
    Ok(Saved { notified })
}

#[tauri::command]
pub fn set_autostart(on: bool) -> Res<()> {
    settings::set_autostart(on)
}

// ---- screen share (runs in the tray process; asked over the pipe) ----

use crate::ipc::{self, Req};
use crate::share;

#[tauri::command]
pub async fn share_state() -> share::UiState {
    match ipc::request(&Req::ShareState) {
        Ok(v) => serde_json::from_value(v).unwrap_or_else(|_| share::offline_state()),
        Err(_) => share::offline_state(),
    }
}

#[tauri::command]
pub async fn share_save(settings: share::settings::Settings) -> Res<()> {
    match ipc::request(&Req::ShareSave { settings: settings.clone() }) {
        Err(e) if e == ipc::NOT_RUNNING => share::save_offline(settings),
        r => r.map(|_| ()),
    }
}

/// Goes live. If the tray app isn't running, starts it in the background
/// first (no window, just the tray icon) and waits for it.
#[tauri::command]
pub async fn share_go_live() -> Res<()> {
    match ipc::request(&Req::ShareStart) {
        Err(e) if e == ipc::NOT_RUNNING => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            std::process::Command::new(exe).spawn().map_err(|e| format!("Couldn't start Afterlight: {e}"))?;
            // The recorder gets up to 15 s to start before the tray app gives up.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                std::thread::sleep(std::time::Duration::from_millis(300));
                match ipc::request(&Req::ShareStart) {
                    Err(e) if e == ipc::NOT_RUNNING && std::time::Instant::now() < deadline => continue,
                    r => return r.map(|_| ()),
                }
            }
        }
        r => r.map(|_| ()),
    }
}

#[tauri::command]
pub async fn share_stop() -> Res<()> {
    ipc::request(&Req::ShareStop).map(|_| ())
}

#[tauri::command]
pub async fn share_kick(id: String) -> Res<()> {
    ipc::request(&Req::ShareKick { id }).map(|_| ())
}

#[tauri::command]
pub fn share_new_password() -> String {
    share::settings::random_password()
}

#[derive(serde::Serialize)]
pub struct MonitorThumb {
    /// JPEG as a data: URL.
    url: String,
    w: u32,
    h: u32,
}

/// A small picture of each monitor, in the Share page's order.
#[tauri::command]
pub async fn share_monitor_thumbs() -> Vec<Option<MonitorThumb>> {
    tauri::async_runtime::spawn_blocking(|| {
        share::win::capture::thumbnails(320)
            .into_iter()
            .map(|t| {
                t.map(|(jpg, w, h)| MonitorThumb {
                    url: format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpg)),
                    w,
                    h,
                })
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}
