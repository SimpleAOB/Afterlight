//! The Afterlight window (Tauri, web UI in web/): Clips, Share and Settings.
//!
//! It runs as `Afterlight.exe --window [--view clips|share|settings]`, a
//! separate process from the tray app, so it costs nothing while closed and a
//! problem in it can never stop recording. Clips and settings are files both
//! processes read; Share is driven in the tray process over `crate::ipc`.

pub mod commands;
pub mod library;
pub mod media;
pub mod paths;
pub mod posters;
pub mod settings;
pub mod shell;

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use tauri::http::{header, Response, StatusCode};
use tauri::{Emitter, Manager};

/// The page asked for on the command line: `--view share`, or the older `--settings`.
pub fn view_arg(args: &[String]) -> &'static str {
    let v = args.iter().position(|a| a == "--view").and_then(|i| args.get(i + 1)).map(String::as_str);
    match v {
        Some("share") => "share",
        Some("settings") => "settings",
        _ if args.iter().any(|a| a == "--settings") => "settings",
        _ => "clips",
    }
}

/// `--session <id>`: show only the clips from that session (a game that just closed).
pub fn session_arg(args: &[String]) -> Option<String> {
    args.iter().position(|a| a == "--session").and_then(|i| args.get(i + 1)).filter(|s| !s.is_empty()).cloned()
}

/// Opened by itself after a game closed: come to the front over whatever is there.
fn bring_forward(w: &tauri::WebviewWindow) {
    let _ = w.unminimize();
    let _ = w.show();
    let _ = w.set_always_on_top(true);
    let _ = w.set_focus();
    let w = w.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        let _ = w.set_always_on_top(false);
    });
}

pub fn run(args: &[String]) {
    // Before Tauri creates its WebView folder: move the old folders if the recorder hasn't yet.
    for note in crate::brand::migrate() {
        paths::log(&note);
    }
    let session = commands::Session::default();
    *session.initial_view.lock().unwrap() = view_arg(args).into();
    *session.initial_session.lock().unwrap() = session_arg(args);
    let auto_opened = session_arg(args).is_some();

    let result = tauri::Builder::default()
        // A second launch (tray double-click while open) just brings this window forward.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            let game_session = session_arg(&argv);
            if let Some(w) = app.get_webview_window("main") {
                if game_session.is_some() {
                    bring_forward(&w);
                } else {
                    let _ = w.unminimize();
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            match game_session {
                Some(id) => {
                    let _ = app.emit("show-session", id);
                }
                None => {
                    let _ = app.emit("show-view", view_arg(&argv));
                }
            }
        }))
        .setup(move |app| {
            if auto_opened {
                if let Some(w) = app.get_webview_window("main") {
                    bring_forward(&w);
                }
            }
            Ok(())
        })
        .manage(session)
        // clip://localhost/<path>: clips, thumbnails and posters for <video> and <img>,
        // with range requests (seeking) and CORS (so frames can be drawn to a canvas).
        .register_asynchronous_uri_scheme_protocol("clip", |_ctx, request, responder| {
            std::thread::spawn(move || responder.respond(serve_file(&request)));
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_library,
            commands::initial_view,
            commands::initial_session,
            commands::set_viewing,
            commands::set_sort,
            commands::save_thumb,
            commands::keyframes,
            commands::crop_clip,
            commands::set_clip_audio,
            commands::fit_preview,
            commands::fit_clip,
            commands::fit_cancel,
            commands::fit_copy_file,
            commands::fit_show,
            commands::rename_clip,
            commands::set_clip_title,
            commands::delete_clip,
            commands::set_favorite,
            commands::copy_file,
            commands::copy_text,
            commands::show_in_folder,
            commands::open_external,
            commands::open_clips_folder,
            commands::rename_game,
            commands::pick_poster,
            commands::clear_poster,
            commands::fetch_poster,
            commands::get_settings,
            commands::save_settings,
            commands::set_autostart,
            commands::share_state,
            commands::share_save,
            commands::share_go_live,
            commands::share_stop,
            commands::share_kick,
            commands::share_new_password,
            commands::share_monitor_thumbs,
        ])
        .run(tauri::generate_context!());
    if let Err(e) = result {
        paths::log(&format!("Window failed: {e}"));
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Only media and images from our own folders (clips, app data, Steam's library art).
fn allowed(path: &std::path::Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if !["mp4", "jpg", "jpeg", "png", "webp", "bmp"].contains(&ext.as_str()) {
        return false;
    }
    let Ok(real) = std::fs::canonicalize(path) else { return false };
    let mut roots = vec![paths::clips_dir(), paths::app_data_dir()];
    if let Some(s) = paths::steam_dir() {
        roots.push(s.join("appcache").join("librarycache"));
    }
    roots.iter().filter_map(|r| std::fs::canonicalize(r).ok()).any(|r| real.starts_with(r))
}

fn content_type(path: &std::path::Path) -> &'static str {
    match path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("mp4") => "video/mp4",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        _ => "image/jpeg",
    }
}

fn serve_file(req: &tauri::http::Request<Vec<u8>>) -> Response<Vec<u8>> {
    let status = |code: StatusCode| Response::builder().status(code).header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*").body(Vec::new()).unwrap();
    let path = PathBuf::from(percent_decode(req.uri().path().trim_start_matches('/')));
    if !allowed(&path) {
        return status(StatusCode::FORBIDDEN);
    }
    let Ok(mut f) = std::fs::File::open(&path) else { return status(StatusCode::NOT_FOUND) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let builder = Response::builder()
        .header(header::CONTENT_TYPE, content_type(&path))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-cache");

    // "bytes=start-end" (end optional). Open-ended reads are sent in 4 MB pieces;
    // the video element asks for the next piece itself.
    const CHUNK: u64 = 4 << 20;
    let range = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("bytes=")).and_then(|v| {
        let (a, b) = v.split_once('-')?;
        let start: u64 = if a.is_empty() { len.saturating_sub(b.parse().ok()?) } else { a.parse().ok()? };
        let end: u64 = if a.is_empty() || b.is_empty() { (start + CHUNK).min(len) - 1 } else { b.parse::<u64>().ok()?.min(len - 1) };
        (start <= end && start < len).then_some((start, end))
    });
    match range {
        Some((start, end)) => {
            let mut buf = vec![0u8; (end - start + 1) as usize];
            if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut buf).is_err() {
                return status(StatusCode::INTERNAL_SERVER_ERROR);
            }
            builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::CONTENT_LENGTH, buf.len())
                .body(buf)
                .unwrap()
        }
        None if req.headers().contains_key(header::RANGE) => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(Vec::new())
            .unwrap(),
        None => {
            // Whole file: fine for images; a video without a Range header is rare.
            let mut buf = Vec::with_capacity(len as usize);
            if f.read_to_end(&mut buf).is_err() {
                return status(StatusCode::INTERNAL_SERVER_ERROR);
            }
            builder.status(StatusCode::OK).header(header::CONTENT_LENGTH, buf.len()).body(buf).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_paths() {
        assert_eq!(super::percent_decode("C%3A%5CUsers%5Cme%5CClip%201.mp4"), "C:\\Users\\me\\Clip 1.mp4");
        assert_eq!(super::percent_decode("a%2"), "a%2");
    }
}
