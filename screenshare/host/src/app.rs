//! The Afterlight Share window (Tauri) and tray icon.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, State, WindowEvent};

use crate::live::{Live, Status};
use crate::media::Controls;
use crate::settings::Settings;
use crate::win::Stream;

const TRAY_IDLE: &[u8] = include_bytes!("../icons/tray-idle.png");
const TRAY_LIVE: &[u8] = include_bytes!("../icons/tray-live.png");

struct Running {
    live: Live,
    stream: Stream,
    controls: Arc<Controls>,
    started: Instant,
    /// For the encoder FPS readout.
    last_frames: (u64, u64, Instant),
}

#[derive(Default)]
pub struct AppState {
    settings: Mutex<Settings>,
    running: Mutex<Option<Running>>,
    tray: Mutex<Option<TrayIcon>>,
    toggle_item: Mutex<Option<MenuItem<tauri::Wry>>>,
}

#[derive(Serialize)]
struct UiState {
    settings: Settings,
    live: bool,
    link: String,
    status: Option<Status>,
    monitors: Vec<String>,
    resolutions: Vec<u32>,
    encoder: Option<EncoderInfo>,
    error: Option<String>,
    uptime_secs: u64,
}

#[derive(Serialize)]
struct EncoderInfo {
    width: u32,
    height: u32,
    fps: f32,
    dropped: u64,
    kbps: u32,
}

fn set_tray_live(app: &AppHandle, live: bool) {
    let st = app.state::<AppState>();
    let tray = st.tray.lock().unwrap().clone();
    if let Some(tray) = tray {
        if let Ok(img) = Image::from_bytes(if live { TRAY_LIVE } else { TRAY_IDLE }) {
            let _ = tray.set_icon(Some(img));
        }
        let _ = tray.set_tooltip(Some(if live { "Afterlight Share: LIVE" } else { "Afterlight Share" }));
    }
    let item = st.toggle_item.lock().unwrap().clone();
    if let Some(item) = item {
        let _ = item.set_text(if live { "Stop sharing" } else { "Go live" });
    }
}

fn start(app: &AppHandle) -> Result<(), String> {
    let st = app.state::<AppState>();
    let mut running = st.running.lock().unwrap();
    if running.is_some() {
        return Ok(());
    }
    let s = st.settings.lock().unwrap().clone();
    let controls = Arc::new(Controls::default());
    controls.bitrate_kbps.store(s.bitrate_kbps, Ordering::Relaxed);
    let live = Live::start(&s, controls.clone())?;
    let stream = Stream::start(&s, controls.clone(), live.sink());
    *running = Some(Running { live, stream, controls, started: Instant::now(), last_frames: (0, 0, Instant::now()) });
    drop(running);
    set_tray_live(app, true);
    Ok(())
}

fn stop(app: &AppHandle) {
    let st = app.state::<AppState>();
    let r = st.running.lock().unwrap().take();
    if let Some(r) = r {
        r.stream.stop();
        r.live.stop();
    }
    set_tray_live(app, false);
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

// ------------------------------------------------------------ commands

#[tauri::command]
fn get_state(st: State<AppState>) -> UiState {
    let settings = st.settings.lock().unwrap().clone();
    let mut running = st.running.lock().unwrap();
    let (status, encoder, error, uptime) = match running.as_mut() {
        Some(r) => {
            let c = &r.controls;
            let frames = c.frames_encoded.load(Ordering::Relaxed);
            let bytes = c.video_bytes.load(Ordering::Relaxed);
            let (pf, pb, pt) = r.last_frames;
            let dt = pt.elapsed().as_secs_f32().max(0.001);
            r.last_frames = (frames, bytes, Instant::now());
            let size = c.out_size.load(Ordering::Relaxed);
            let enc = EncoderInfo {
                width: size >> 16,
                height: size & 0xffff,
                fps: (frames.saturating_sub(pf)) as f32 / dt,
                dropped: c.frames_dropped.load(Ordering::Relaxed),
                kbps: ((bytes.saturating_sub(pb)) as f32 * 8.0 / dt / 1000.0) as u32,
            };
            (Some(r.live.status()), Some(enc), c.error.lock().unwrap().clone(), r.started.elapsed().as_secs())
        }
        None => (None, None, None, 0),
    };
    UiState {
        link: settings.share_link(),
        live: running.is_some(),
        settings,
        status,
        monitors: crate::win::capture::monitors().into_iter().map(|m| m.label).collect(),
        resolutions: crate::settings::RESOLUTIONS.to_vec(),
        encoder,
        error,
        uptime_secs: uptime,
    }
}

/// Save settings. While live: a bitrate change applies instantly; picture
/// settings restart capture/encoding (viewers stay connected); server, room or
/// password changes reconnect everything.
#[tauri::command]
fn save_settings(app: AppHandle, st: State<AppState>, mut settings: Settings) -> Result<(), String> {
    settings.sanitize();
    let old = st.settings.lock().unwrap().clone();
    settings.save().map_err(|e| format!("Couldn't save settings: {e}"))?;
    *st.settings.lock().unwrap() = settings.clone();

    let is_live = st.running.lock().unwrap().is_some();
    if !is_live {
        return Ok(());
    }
    let net_changed = old.server != settings.server
        || old.host_token != settings.host_token
        || old.room != settings.room
        || old.password != settings.password
        || old.max_viewers != settings.max_viewers
        || old.udp_port != settings.udp_port;
    let picture_changed = old.monitor != settings.monitor
        || old.height != settings.height
        || old.fps != settings.fps
        || old.quality != settings.quality
        || old.keyframe_secs != settings.keyframe_secs
        || old.audio != settings.audio
        || old.audio_kbps != settings.audio_kbps;
    if net_changed {
        stop(&app);
        return start(&app);
    }
    let mut running = st.running.lock().unwrap();
    if let Some(r) = running.as_mut() {
        r.controls.bitrate_kbps.store(settings.bitrate_kbps, Ordering::Relaxed);
        if picture_changed {
            // Same Controls: the network side sends keyframe requests there.
            // The new encoder starts with a keyframe, so viewers just see the
            // picture change after a short pause.
            let placeholder = Stream::idle();
            let old_stream = std::mem::replace(&mut r.stream, placeholder);
            old_stream.stop();
            r.controls.frames_encoded.store(0, Ordering::Relaxed);
            r.controls.video_bytes.store(0, Ordering::Relaxed);
            r.last_frames = (0, 0, Instant::now());
            r.stream = Stream::start(&settings, r.controls.clone(), r.live.sink());
        }
    }
    Ok(())
}

#[tauri::command]
fn go_live(app: AppHandle) -> Result<(), String> {
    start(&app)
}

#[tauri::command]
fn stop_live(app: AppHandle) {
    stop(&app);
}

#[tauri::command]
fn kick(st: State<AppState>, id: String) {
    if let Some(r) = st.running.lock().unwrap().as_ref() {
        r.live.kick(&id);
    }
}

#[tauri::command]
fn new_password() -> String {
    crate::settings::random_password()
}

// ------------------------------------------------------------ app

pub fn run() {
    let state = AppState::default();
    *state.settings.lock().unwrap() = Settings::load();

    let result = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| show_window(app)))
        .manage(state)
        .setup(|app| {
            let handle = app.handle().clone();
            let toggle = MenuItem::with_id(app, "toggle", "Go live", true, None::<&str>)?;
            let open = MenuItem::with_id(app, "open", "Open Afterlight Share", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &toggle, &quit])?;
            let tray = TrayIconBuilder::with_id("main")
                .icon(Image::from_bytes(TRAY_IDLE)?)
                .tooltip("Afterlight Share")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "open" => show_window(app),
                    "toggle" => {
                        let live = app.state::<AppState>().running.lock().unwrap().is_some();
                        if live {
                            stop(app);
                        } else if let Err(e) = start(app) {
                            crate::log!("Go live failed: {e}");
                            show_window(app);
                        }
                    }
                    "quit" => {
                        stop(app);
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        show_window(tray.app_handle());
                    }
                })
                .build(app)?;
            let st = handle.state::<AppState>();
            *st.tray.lock().unwrap() = Some(tray);
            *st.toggle_item.lock().unwrap() = Some(toggle);
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps sharing running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![get_state, save_settings, go_live, stop_live, kick, new_password])
        .run(tauri::generate_context!());
    if let Err(e) = result {
        crate::log!("Afterlight Share window failed: {e}");
    }
}
