//! Live P2P screen sharing to browser viewers (WebRTC via str0m, H.264 NVENC
//! and Opus). Runs inside the tray process next to the recorder, so going live
//! works with the window closed. The window drives it through `crate::ipc`.

pub mod auto;
pub mod live;
pub mod media;
pub mod opus_enc;
pub mod settings;
pub mod win;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use live::{Live, Status};
use media::Controls;
use settings::Settings;
use win::Stream;

struct Running {
    live: Live,
    stream: Stream,
    controls: Arc<Controls>,
    started: Instant,
    /// For the encoder FPS readout.
    last_frames: (u64, u64, Instant),
    /// Auto quality state (None when Auto is off).
    auto: Option<auto::Auto>,
    /// Ends this session's Auto thread.
    auto_stop: Arc<AtomicBool>,
}

struct Share {
    settings: Mutex<Settings>,
    running: Mutex<Option<Running>>,
    /// Called when going live or stopping (the tray updates its icon).
    on_change: OnceLock<fn()>,
}

fn share() -> &'static Share {
    static S: OnceLock<Share> = OnceLock::new();
    S.get_or_init(|| Share { settings: Mutex::new(Settings::load()), running: Mutex::new(None), on_change: OnceLock::new() })
}

/// What the Share page shows.
#[derive(Serialize, Deserialize, Default)]
pub struct UiState {
    pub settings: Settings,
    pub live: bool,
    pub link: String,
    pub status: Option<Status>,
    pub monitors: Vec<String>,
    pub resolutions: Vec<u32>,
    pub encoder: Option<EncoderInfo>,
    pub error: Option<String>,
    pub uptime_secs: u64,
    /// Apps that have played sound, to pick from for exclude_apps.
    #[serde(default)]
    pub audio_apps: Vec<String>,
    /// False when the tray app isn't running (the window shows settings only).
    #[serde(default)]
    pub available: bool,
}

#[derive(Serialize, Deserialize)]
pub struct EncoderInfo {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub dropped: u64,
    pub kbps: u32,
}

/// The tray app started: a fresh room name, so each session has its own link.
pub fn new_room() {
    let mut s = share().settings.lock().unwrap();
    s.room = settings::random_room();
    if let Err(e) = s.save() {
        crate::log!("Couldn't save share settings: {e}");
    }
    crate::log!("Share room for this session: {}", s.room);
}

pub fn set_on_change(f: fn()) {
    let _ = share().on_change.set(f);
}

fn changed() {
    if let Some(f) = share().on_change.get() {
        f();
    }
}

pub fn is_live() -> bool {
    share().running.lock().unwrap().is_some()
}

/// While live: (state, viewers watching, problem message) for the tray.
pub fn summary() -> Option<(String, usize, String)> {
    let running = share().running.lock().unwrap();
    let r = running.as_ref()?;
    let st = r.live.status();
    let watching = st.viewers.iter().filter(|v| v.state == "watching").count();
    let err = r.controls.error.lock().unwrap().clone();
    let state = if err.is_some() { "error".to_string() } else { st.state };
    Some((state, watching, err.unwrap_or(st.message)))
}

/// The relay's landing page (the server address alone, no room or password).
pub fn site() -> String {
    share().settings.lock().unwrap().server.trim_end_matches('/').to_string()
}

pub fn link() -> String {
    share().settings.lock().unwrap().share_link()
}

pub fn has_server() -> bool {
    !share().settings.lock().unwrap().server.is_empty()
}

pub fn start() -> Result<(), String> {
    let sh = share();
    let mut running = sh.running.lock().unwrap();
    if running.is_some() {
        return Ok(());
    }
    let s = sh.settings.lock().unwrap().clone();
    let controls = Arc::new(Controls::default());
    let auto = new_auto(&s);
    let eff = effective(&s, auto.as_ref());
    controls.bitrate_kbps.store(eff.bitrate_kbps, Ordering::Relaxed);
    if let Some(a) = &auto {
        controls.bwe_desired_kbps.store(a.ceiling(), Ordering::Relaxed);
        crate::log!("Auto: starting at {}p{} {} kbps", a.step().height, a.step().fps, a.kbps);
    }
    controls.link_preview.store(s.link_preview, Ordering::Relaxed);
    *controls.next_snapshot.lock().unwrap() = Some(Instant::now() + media::SNAPSHOT_FIRST);
    let live = Live::start(&s, controls.clone())?;
    let stream = Stream::start(&eff, controls.clone(), live.sink());
    let auto_stop = Arc::new(AtomicBool::new(false));
    {
        let stop = auto_stop.clone();
        let _ = std::thread::Builder::new().name("share-auto".into()).spawn(move || auto_loop(stop));
    }
    *running = Some(Running { live, stream, controls, started: Instant::now(), last_frames: (0, 0, Instant::now()), auto, auto_stop });
    drop(running);
    changed();
    Ok(())
}

/// Auto state for these settings, or None when Auto is off.
fn new_auto(s: &Settings) -> Option<auto::Auto> {
    if !s.auto {
        return None;
    }
    let mons = win::capture::monitors();
    let m = mons.get(s.monitor as usize).or(mons.first());
    let (w, h) = m.map(|m| (m.width, m.height)).unwrap_or((1920, 1080));
    Some(auto::Auto::new(w, h))
}

/// The settings the stream runs with: Auto's picks in place of the manual ones.
fn effective(s: &Settings, auto: Option<&auto::Auto>) -> Settings {
    let mut e = s.clone();
    if let Some(a) = auto {
        e.height = a.step().height;
        e.fps = a.step().fps;
        e.bitrate_kbps = a.kbps;
    }
    e
}

/// Restart capture/encoding with new picture settings; viewers stay connected.
fn restart_stream(r: &mut Running, eff: &Settings) {
    // Same Controls: the network side sends keyframe requests there. The new
    // encoder starts with a keyframe, so viewers just see the picture change
    // after a short pause.
    let old_stream = std::mem::replace(&mut r.stream, Stream::idle());
    old_stream.stop();
    r.controls.frames_encoded.store(0, Ordering::Relaxed);
    r.controls.video_bytes.store(0, Ordering::Relaxed);
    r.last_frames = (0, 0, Instant::now());
    r.stream = Stream::start(eff, r.controls.clone(), r.live.sink());
}

/// While live with Auto on: every second, fit the bitrate (and when needed
/// the picture size) to the viewers' connections.
fn auto_loop(stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let s = share().settings.lock().unwrap().clone();
        let mut running = share().running.lock().unwrap();
        let Some(r) = running.as_mut() else { break };
        if r.auto_stop.load(Ordering::Relaxed) || !Arc::ptr_eq(&r.auto_stop, &stop) {
            break;
        }
        let Some(a) = r.auto.as_mut() else { continue };
        let st = r.live.status();
        let watching: Vec<_> = st.viewers.iter().filter(|v| v.state == "watching").collect();
        let weakest = watching.iter().map(|v| v.bwe_kbps).filter(|k| *k > 0).min();
        let switch = a.tick(Instant::now(), weakest, s.auto_pct);
        r.controls.bitrate_kbps.store(a.kbps, Ordering::Relaxed);
        r.controls.bwe_desired_kbps.store(a.ceiling(), Ordering::Relaxed);
        if switch.is_some() {
            let st = a.step().clone();
            crate::log!("Auto: {}p{} at {} kbps (weakest viewer {:?} kbps)", st.height, st.fps, a.kbps, weakest);
            let eff = effective(&s, r.auto.as_ref());
            restart_stream(r, &eff);
        }
    }
}

pub fn stop() {
    let r = share().running.lock().unwrap().take();
    if let Some(r) = r {
        r.auto_stop.store(true, Ordering::Relaxed);
        r.stream.stop();
        r.live.stop();
        changed();
    }
}

pub fn kick(id: &str) {
    if let Some(r) = share().running.lock().unwrap().as_ref() {
        r.live.kick(id);
    }
}

pub fn state() -> UiState {
    let sh = share();
    let settings = sh.settings.lock().unwrap().clone();
    let mut running = sh.running.lock().unwrap();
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
    let mut settings = settings;
    settings.owner.clear(); // never leaves this process
    UiState {
        link: settings.share_link(),
        live: running.is_some(),
        settings,
        status,
        monitors: win::capture::monitors().into_iter().map(|m| m.label).collect(),
        resolutions: settings::RESOLUTIONS.to_vec(),
        encoder,
        error,
        uptime_secs: uptime,
        audio_apps: win::audio::audio_apps(),
        available: true,
    }
}

/// Save from the window while the tray app isn't running.
pub fn save_offline(mut settings: Settings) -> Result<(), String> {
    settings.owner = Settings::load().owner;
    settings.sanitize();
    settings.save().map_err(|e| format!("Couldn't save: {e}"))
}

/// Settings as saved on disk, for the window when the tray app isn't running.
pub fn offline_state() -> UiState {
    let mut settings = Settings::load();
    settings.owner.clear();
    UiState {
        link: settings.share_link(),
        settings,
        monitors: win::capture::monitors().into_iter().map(|m| m.label).collect(),
        resolutions: settings::RESOLUTIONS.to_vec(),
        audio_apps: win::audio::audio_apps(),
        ..Default::default()
    }
}

/// Save settings. While live: a bitrate change applies instantly; picture
/// settings restart capture/encoding (viewers stay connected); server, room or
/// password changes reconnect everything.
pub fn save(mut settings: Settings) -> Result<(), String> {
    settings.sanitize();
    let sh = share();
    let old = sh.settings.lock().unwrap().clone();
    // The owner secret is never shown in the window: keep ours.
    settings.owner = old.owner.clone();
    settings.save().map_err(|e| format!("Couldn't save: {e}"))?;
    *sh.settings.lock().unwrap() = settings.clone();

    if !is_live() {
        return Ok(());
    }
    let net_changed = old.server != settings.server
        || old.name != settings.name
        || old.room != settings.room
        || old.password != settings.password
        || old.max_viewers != settings.max_viewers
        || old.udp_port != settings.udp_port
        // Auto turns on bandwidth estimation, which is set per connection.
        || old.auto != settings.auto;
    let picture_changed = old.monitor != settings.monitor
        || (!settings.auto && (old.height != settings.height || old.fps != settings.fps))
        || old.quality != settings.quality
        || old.keyframe_secs != settings.keyframe_secs
        || old.audio != settings.audio
        || old.audio_kbps != settings.audio_kbps
        || old.exclude_apps != settings.exclude_apps;
    if net_changed {
        stop();
        return start();
    }
    let mut running = sh.running.lock().unwrap();
    if let Some(r) = running.as_mut() {
        if settings.auto {
            if old.monitor != settings.monitor {
                r.auto = new_auto(&settings);
            }
        } else {
            r.controls.bitrate_kbps.store(settings.bitrate_kbps, Ordering::Relaxed);
        }
        if old.link_preview != settings.link_preview {
            r.controls.link_preview.store(settings.link_preview, Ordering::Relaxed);
            if settings.link_preview {
                // Turned back on: send a fresh still right away.
                *r.controls.next_snapshot.lock().unwrap() = Some(Instant::now());
            } else {
                r.live.sink().snapshot(None);
            }
        }
        if picture_changed {
            let eff = effective(&settings, r.auto.as_ref());
            restart_stream(r, &eff);
        }
    }
    Ok(())
}
